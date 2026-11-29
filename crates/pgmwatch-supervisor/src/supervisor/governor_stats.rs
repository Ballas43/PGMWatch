use super::{SupervisorState, WsBroadcast};
use crate::stats::{collect_platform_stats, ChannelStatsUpdate, PlatformStatsCaches};
use crate::worker_bridge::send_worker_cmd;
use chrono::Utc;
use pgmwatch_core::db::DbCommand;
use pgmwatch_core::grid::{
    apply_overrides_to_samples, filter_samples_by_window, floor_to_minute_utc,
    prepare_accounting_samples, summarize_grid,
};
use pgmwatch_core::ipc::SupervisorToWorker;
use pgmwatch_core::models::{
    AlertState, ChannelConfig, FeedTier, GridSample, MetricStatus, Platform, TriStateMetric,
};
use std::collections::HashMap;
use std::sync::Arc;

const SHED_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(6);

#[derive(Debug, Clone)]
struct ShedCandidate {
    id: String,
    configured_tier: FeedTier,
    effective_tier: FeedTier,
    rx_kbps: f32,
    priority: u8,
}

/// 3-stage graceful degradation ladder across all platforms:
/// 1. Step down `MASTER` channels (1080p60 -> 480p/SD `Simulcast`) FIRST so video stays visible.
/// 2. Only once all `MASTER` feeds are stepped down, shed `SIMULCAST`-configured feeds to `Light` (audio-only).
/// 3. Last resort: if still over budget after all `SIMULCAST`-configured feeds are `Light`, shed
///    stepped-down `MASTER` feeds (`Simulcast` -> `Light`).
///
/// Within each stage, pick the highest current bitrate (`rx_kbps`) first so WAN drops fastest.
fn pick_shed_victim(candidates: &[ShedCandidate]) -> Option<(String, FeedTier)> {
    // Stage 1: MASTER (1080p60) -> SIMULCAST (<=480p)
    if let Some(c) = candidates
        .iter()
        .filter(|c| c.effective_tier == FeedTier::Master)
        .max_by_key(|c| (c.rx_kbps.max(0.0) as u64, c.priority))
    {
        return Some((c.id.clone(), FeedTier::Simulcast));
    }

    // Stage 2: SIMULCAST-configured feeds -> LIGHT (audio-only / lowest)
    if let Some(c) = candidates
        .iter()
        .filter(|c| {
            c.configured_tier == FeedTier::Simulcast && c.effective_tier == FeedTier::Simulcast
        })
        .max_by_key(|c| (c.rx_kbps.max(0.0) as u64, c.priority))
    {
        return Some((c.id.clone(), FeedTier::Light));
    }

    // Stage 3: Last resort — stepped-down MASTER feeds -> LIGHT
    candidates
        .iter()
        .filter(|c| c.effective_tier == FeedTier::Simulcast)
        .max_by_key(|c| (c.rx_kbps.max(0.0) as u64, c.priority))
        .map(|c| (c.id.clone(), FeedTier::Light))
}

pub(super) fn build_stats_http_client(bind_ip: &str) -> reqwest::Client {
    let mut builder = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36");
    if let Some(ip) = (!bind_ip.trim().is_empty())
        .then(|| bind_ip.trim().parse::<std::net::IpAddr>().ok())
        .flatten()
    {
        builder = builder.local_address(ip);
    }
    builder.build().unwrap_or_default()
}

impl SupervisorState {
    pub async fn start_background_tasks(self: &Arc<Self>) {
        self.spawn_enabled_workers().await;

        let gov_state = Arc::clone(self);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
            let mut shutdown_rx = gov_state.subscribe_shutdown();
            let mut ticks = 0u64;
            loop {
                tokio::select! {
                    _ = interval.tick() => {}
                    _ = shutdown_rx.changed() => break,
                }
                if *shutdown_rx.borrow() {
                    break;
                }
                ticks += 1;
                if ticks % 2 == 1 {
                    gov_state.run_governor_tick().await;
                }
                let snap = gov_state.snapshot_for_periodic_ws().await;
                let _ = gov_state.ws_tx.send(WsBroadcast::Snapshot {
                    snapshot: Box::new(snap),
                });
            }
        });

        // Auto-poll enabled Offline / ExtractorErr channels so pre-live links seamlessly go live
        // without requiring manual Retry clicks. Polls every 20s near/during broadcast (60s far outside).
        let offline_state = Arc::clone(self);
        tokio::spawn(async move {
            struct PollGuard {
                set: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
                id: String,
            }
            impl Drop for PollGuard {
                fn drop(&mut self) {
                    if let Ok(mut g) = self.set.lock() {
                        g.remove(&self.id);
                    }
                }
            }

            let in_flight_polls: Arc<std::sync::Mutex<std::collections::HashSet<String>>> =
                Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(20));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            // Skip the immediate t=0 tick so initial startup workers finish resolving first.
            interval.tick().await;
            let mut shutdown_rx = offline_state.subscribe_shutdown();
            let mut poll_tick = 0u64;
            loop {
                tokio::select! {
                    _ = interval.tick() => {}
                    _ = shutdown_rx.changed() => break,
                }
                if *shutdown_rx.borrow() {
                    break;
                }
                poll_tick += 1;

                let (sched_start, sched_end) = {
                    let s = offline_state.show.read().await;
                    (s.scheduled_start_at, s.scheduled_end_at)
                };
                let now = Utc::now();
                let far_outside_window = sched_start
                    .is_some_and(|st| now < st - chrono::Duration::minutes(15))
                    || sched_end.is_some_and(|en| now > en + chrono::Duration::minutes(15));
                if far_outside_window && poll_tick % 3 != 1 {
                    continue;
                }
                let cadence_secs = if far_outside_window { 60 } else { 20 };

                let active_worker_ids: std::collections::HashSet<String> = {
                    let workers = offline_state.workers.lock().await;
                    workers.keys().cloned().collect()
                };
                let now_utc = Utc::now();
                let candidates: Vec<(ChannelConfig, FeedTier)> = {
                    let mut map = offline_state.channels.write().await;
                    let mut out = Vec::new();
                    for m in map.values_mut() {
                        if !m.config.enabled {
                            continue;
                        }
                        if crate::supervisor::is_channel_past_broadcast_end(
                            sched_end,
                            m.config.broadcast_delay_secs,
                            now_utc,
                        ) {
                            if m.tracker.state != AlertState::Offline
                                || m.tracker.status_reason.as_deref()
                                    != Some("Broadcast window ended")
                            {
                                m.tracker.set_external_state(
                                    AlertState::Offline,
                                    "Broadcast window ended",
                                );
                            }
                            continue;
                        }
                        if active_worker_ids.contains(&m.config.id) {
                            continue;
                        }
                        let stuck_reacquiring = m.tracker.state == AlertState::Reacquiring
                            && (now_utc - m.updated_at).num_seconds() >= 90;
                        if stuck_reacquiring {
                            m.tracker.set_external_state(
                                AlertState::ExtractorErr,
                                "Reconnection timed out; retrying automatically",
                            );
                        }
                        if matches!(
                            m.tracker.state,
                            AlertState::Offline | AlertState::ExtractorErr
                        ) {
                            out.push((m.config.clone(), m.effective_tier));
                        }
                    }
                    out
                };

                for (ch, eff_tier) in candidates {
                    {
                        let Ok(mut set) = in_flight_polls.lock() else {
                            continue;
                        };
                        if !set.insert(ch.id.clone()) {
                            continue;
                        }
                    }
                    let guard = PollGuard {
                        set: Arc::clone(&in_flight_polls),
                        id: ch.id.clone(),
                    };
                    let st = Arc::clone(&offline_state);
                    tokio::spawn(async move {
                        let _guard = guard;
                        if *st.shutdown_tx.borrow() {
                            return;
                        }
                        st.resolver.invalidate_url(&ch.url).await;
                        match st
                            .resolver
                            .resolve(&ch.url, ch.platform, eff_tier, ch.live_streams_only)
                            .await
                        {
                            Ok(_) => {
                                if *st.shutdown_tx.borrow() {
                                    return;
                                }
                                // Cache now holds the live resolved media URL; spawn worker immediately.
                                let still_offline = {
                                    let map = st.channels.read().await;
                                    map.get(&ch.id).is_some_and(|m| {
                                        m.config.enabled
                                            && m.config.url == ch.url
                                            && matches!(
                                                m.tracker.state,
                                                AlertState::Offline | AlertState::ExtractorErr
                                            )
                                    })
                                };
                                if still_offline {
                                    tracing::info!(
                                        channel_id = %ch.id,
                                        "Pre-live/offline stream is now live; auto-starting worker"
                                    );
                                    st.reload_channel_worker(&ch.id).await;
                                }
                            }
                            Err(crate::resolver::ResolveError::LoginGated(msg)) => {
                                if let Some(m) = st.channels.write().await.get_mut(&ch.id)
                                    && m.config.enabled
                                    && m.config.url == ch.url
                                {
                                    m.tracker.set_external_state(AlertState::LoginGated, msg);
                                }
                            }
                            Err(crate::resolver::ResolveError::Offline(_)) => {
                                if let Some(m) = st.channels.write().await.get_mut(&ch.id)
                                    && m.config.enabled
                                    && m.config.url == ch.url
                                    && m.tracker.state == AlertState::Offline
                                {
                                    m.tracker.set_external_state(
                                        AlertState::Offline,
                                        format!(
                                            "Waiting for live stream (auto-checking every {cadence_secs}s)"
                                        ),
                                    );
                                }
                            }
                            Err(crate::resolver::ResolveError::ExtractorFailed(_)) => {
                                // Keep existing status reason until stream comes online.
                            }
                        }
                    });
                }
            }
        });

        let stats_state = Arc::clone(self);
        tokio::spawn(async move {
            let mut active_bind_ip = stats_state.cfg.read().await.server.outbound_bind_ip.clone();
            let mut client = build_stats_http_client(&active_bind_ip);
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(10));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut shutdown_rx = stats_state.subscribe_shutdown();
            let mut tick = 0u64;
            loop {
                let force_refresh = tokio::select! {
                    _ = interval.tick() => false,
                    _ = stats_state.stats_notify.notified() => true,
                    _ = shutdown_rx.changed() => break,
                };
                if *shutdown_rx.borrow() {
                    break;
                }
                let desired_bind = stats_state.cfg.read().await.server.outbound_bind_ip.clone();
                if desired_bind != active_bind_ip {
                    client = build_stats_http_client(&desired_bind);
                    active_bind_ip = desired_bind;
                }
                tick += 1;
                stats_state
                    .run_stats_tick(&client, tick, force_refresh || tick == 1)
                    .await;
            }
        });

        self.spawn_tiktok_bridge().await;
        self.spawn_chat_bridge().await;
    }

    async fn run_governor_tick(self: &Arc<Self>) {
        // Auto-stop workers whose broadcast end window (+ per-channel delay + grace) has passed,
        // suppressing post-show errors and freeing GPU/WAN immediately.
        let sched_end = self.show.read().await.scheduled_end_at;
        if sched_end.is_some() {
            let now = Utc::now();
            let active_ids: std::collections::HashSet<String> = {
                let workers = self.workers.lock().await;
                workers.keys().cloned().collect()
            };
            let mut to_stop = Vec::new();
            let mut resolve_ids = Vec::new();
            {
                let mut map = self.channels.write().await;
                for m in map.values_mut() {
                    if !m.config.enabled {
                        continue;
                    }
                    if crate::supervisor::is_channel_past_broadcast_end(
                        sched_end,
                        m.config.broadcast_delay_secs,
                        now,
                    ) {
                        if active_ids.contains(&m.config.id) {
                            to_stop.push(m.config.id.clone());
                        }
                        if let Some(inc_id) = m.active_incident_id.take() {
                            resolve_ids.push(inc_id);
                        }
                        if m.tracker.state != AlertState::Offline
                            || m.tracker.status_reason.as_deref() != Some("Broadcast window ended")
                        {
                            m.tracker.set_external_state(
                                AlertState::Offline,
                                "Broadcast window ended",
                            );
                        }
                    }
                }
            }
            for id in &to_stop {
                tracing::info!(channel_id = %id, "Broadcast end window reached (with delay); auto-stopping worker");
                self.stop_worker(id).await;
            }
            if !resolve_ids.is_empty() {
                let show_id = self.show.read().await.show_id.clone();
                let resolved_list: Vec<_> = {
                    let mut incidents = self.incidents.write().await;
                    let mut out = Vec::new();
                    for inc_id in &resolve_ids {
                        if let Some(inc) = incidents.iter_mut().find(|i| &i.id == inc_id)
                            && inc.resolved_at.is_none()
                        {
                            inc.resolved_at = Some(now);
                            inc.acknowledged = true;
                            inc.duration_secs =
                                (now - inc.started_at).num_milliseconds() as f64 / 1000.0;
                            out.push(inc.clone());
                        }
                    }
                    out
                };
                for inc in resolved_list {
                    self.db
                        .enqueue(DbCommand::UpsertIncident {
                            show_id: show_id.clone(),
                            incident: inc,
                        })
                        .await;
                }
            }
            if !to_stop.is_empty() {
                self.broadcast_snapshot().await;
            }
        }

        let active_worker_ids: std::collections::HashSet<String> = {
            let workers = self.workers.lock().await;
            workers.keys().cloned().collect()
        };
        let active_workers = active_worker_ids.len();
        let (shed_channels, wan_kbps, max_lat_pct) = {
            let map = self.channels.read().await;
            let mut wan = 0.0f32;
            let mut max_lat = 0.0f32;
            let mut shed = 0usize;
            for c in map.values() {
                if !active_worker_ids.contains(&c.config.id) {
                    continue;
                }
                // Account for wire-level container/TLS/TCP-IP framing on top of demuxed AVPacket bytes:
                // MPEG-TS HLS (YouTube/Twitch) adds ~14% overhead; fMP4/FLV/RTMP adds ~8%.
                let wire_overhead = match c.config.platform {
                    Platform::Youtube | Platform::Twitch => 1.14,
                    _ => 1.08,
                };
                wan += c.rx_kbps * wire_overhead;
                let frame_ms = if c.video.fps > 1.0 { 1000.0 / c.video.fps } else { 33.3 };
                let lat = (c.video.decode_ms / frame_ms) * 100.0;
                max_lat = max_lat.max(lat);
                if c.forced_light || c.effective_tier != c.config.tier {
                    shed += 1;
                }
            }
            (shed, wan, max_lat)
        };

        let aux_rx_mbps = {
            let mse_bytes = ((self.mse_hubs.take_rx_bytes() as f64) * 1.08) as u64;
            let http_bytes = crate::stats::take_http_rx_bytes();
            let bytes = mse_bytes.saturating_add(http_bytes);
            let now = std::time::Instant::now();
            let mut sample = self.mse_rx_sample.lock().await;
            let elapsed = now.duration_since(sample.0).as_secs_f64();
            if elapsed >= 0.25 {
                let instant_mbps = ((bytes as f64) * 8.0 / (elapsed * 1_000_000.0)) as f32;
                let smoothed = if bytes == 0 && sample.1 < 0.05 {
                    0.0
                } else {
                    sample.1 * 0.4 + instant_mbps * 0.6
                };
                *sample = (now, smoothed);
                smoothed
            } else {
                sample.1
            }
        };

        let (thumb_fps, preferred_luid) = {
            let c = self.cfg.read().await;
            let luid = if !c.media.master_gpu_luid.trim().is_empty() {
                c.media.master_gpu_luid.clone()
            } else {
                c.media.simulcast_gpu_luid.clone()
            };
            (c.media.thumbnail_fps, luid)
        };
        let decision = {
            let mut gov = self.governor.lock().await;
            gov.set_preferred_gpu_luid(preferred_luid);
            gov.evaluate(
                active_workers,
                shed_channels,
                (wan_kbps / 1000.0) + aux_rx_mbps,
                max_lat_pct,
                thumb_fps,
            )
        };

        *self.governor_tel.write().await = decision.telemetry.clone();

        let fps_changed = {
            let mut last = self.last_thumb_fps.lock().await;
            let changed = last
                .map(|prev| (prev - decision.target_thumbnail_fps).abs() > 0.01)
                .unwrap_or(true);
            if changed {
                *last = Some(decision.target_thumbnail_fps);
            }
            changed
        };
        if fps_changed {
            let mut workers = self.workers.lock().await;
            for w in workers.values_mut() {
                let _ = send_worker_cmd(
                    &mut w.stdin,
                    &SupervisorToWorker::SetThumbnailFps {
                        fps: decision.target_thumbnail_fps,
                    },
                )
                .await;
            }
        }

        if decision.telemetry.degradation_stage > 0 {
            *self.recovery_healthy_ticks.lock().await = 0;
        }

        if decision.shed_to_light {
            let now = std::time::Instant::now();
            let in_cooldown = self
                .shed_cooldown_until
                .lock()
                .await
                .is_some_and(|until| now < until);
            let victim: Option<(ChannelConfig, FeedTier)> = if in_cooldown {
                None
            } else {
                let mut map = self.channels.write().await;
                let candidates: Vec<ShedCandidate> = map
                    .values()
                    .filter(|c| c.config.enabled && active_worker_ids.contains(&c.config.id))
                    .map(|c| ShedCandidate {
                        id: c.config.id.clone(),
                        configured_tier: c.config.tier,
                        effective_tier: c.effective_tier,
                        rx_kbps: c.rx_kbps,
                        priority: c.config.priority,
                    })
                    .collect();
                pick_shed_victim(&candidates).and_then(|(id, target_tier)| {
                    map.get_mut(&id).map(|m| {
                        m.effective_tier = target_tier;
                        (m.config.clone(), target_tier)
                    })
                })
            };
            if let Some((ch, target_tier)) = victim {
                *self.shed_cooldown_until.lock().await = Some(now + SHED_COOLDOWN);
                let st = Arc::clone(self);
                tokio::spawn(async move {
                    let resolved = match st
                        .resolver
                        .resolve(&ch.url, ch.platform, target_tier, ch.live_streams_only)
                        .await
                    {
                        Ok(r) => Some(r),
                        Err(_) => st.resolved_media.read().await.get(&ch.id).cloned(),
                    };
                    let still_target = st
                        .channels
                        .read()
                        .await
                        .get(&ch.id)
                        .map(|m| m.effective_tier == target_tier)
                        .unwrap_or(false);
                    if !still_target {
                        return;
                    }
                    st.mse_hubs.invalidate(&ch.id).await;
                    if let Some(res) = resolved {
                        st.resolved_media.write().await.insert(ch.id.clone(), res.clone());
                        let mut workers = st.workers.lock().await;
                        if let Some(w) = workers.get_mut(&ch.id) {
                            let _ = send_worker_cmd(
                                &mut w.stdin,
                                &SupervisorToWorker::UpdateStream {
                                    resolved_url: res.stream_url,
                                    audio_url: res.audio_url,
                                    headers: res.headers,
                                    tier: target_tier,
                                },
                            )
                            .await;
                        }
                    }
                });
            }
        } else if decision.telemetry.degradation_stage == 0 {
            let ticks = {
                let mut g = self.recovery_healthy_ticks.lock().await;
                *g += 1;
                *g
            };
            if ticks >= 8 {
                *self.recovery_healthy_ticks.lock().await = 0;
                // Recover stepped-down MASTER channels first (Simulcast->Master, or Stage-3 Light->Simulcast),
                // then shed SIMULCAST channels (Light->Simulcast).
                let recover_cand: Option<(ChannelConfig, FeedTier)> = {
                    let map = self.channels.read().await;
                    map.values()
                        .filter(|c| {
                            c.config.enabled
                                && active_worker_ids.contains(&c.config.id)
                                && c.effective_tier == FeedTier::Simulcast
                                && c.config.tier == FeedTier::Master
                                && !c.forced_light
                        })
                        .min_by_key(|c| c.config.priority)
                        .map(|c| (c.config.clone(), FeedTier::Master))
                        .or_else(|| {
                            map.values()
                                .filter(|c| {
                                    c.config.enabled
                                        && active_worker_ids.contains(&c.config.id)
                                        && c.effective_tier == FeedTier::Light
                                        && matches!(
                                            c.config.tier,
                                            FeedTier::Master | FeedTier::Simulcast
                                        )
                                        && !c.forced_light
                                })
                                .min_by_key(|c| {
                                    (
                                        if c.config.tier == FeedTier::Master { 0u8 } else { 1u8 },
                                        c.config.priority,
                                    )
                                })
                                .map(|c| (c.config.clone(), FeedTier::Simulcast))
                        })
                };
                if let Some((ch, target_tier)) = recover_cand {
                    let admit_ok = self.governor.lock().await.admit_tier_upgrade().is_ok();
                    if admit_ok {
                        let st = Arc::clone(self);
                        tokio::spawn(async move {
                            if let Ok(resolved) = st
                                .resolver
                                .resolve(
                                    &ch.url,
                                    ch.platform,
                                    target_tier,
                                    ch.live_streams_only,
                                )
                                .await
                            {
                                let expected_prev = if target_tier == FeedTier::Master {
                                    FeedTier::Simulcast
                                } else {
                                    FeedTier::Light
                                };
                                let upgraded = {
                                    let mut map = st.channels.write().await;
                                    if let Some(m) = map.get_mut(&ch.id)
                                        && m.config.enabled
                                        && m.effective_tier == expected_prev
                                        && !m.forced_light
                                    {
                                        m.effective_tier = target_tier;
                                        true
                                    } else {
                                        false
                                    }
                                };
                                if !upgraded {
                                    return;
                                }
                                st.mse_hubs.invalidate(&ch.id).await;
                                st.resolved_media
                                    .write()
                                    .await
                                    .insert(ch.id.clone(), resolved.clone());
                                let mut workers = st.workers.lock().await;
                                if let Some(w) = workers.get_mut(&ch.id) {
                                    let _ = send_worker_cmd(
                                        &mut w.stdin,
                                        &SupervisorToWorker::UpdateStream {
                                            resolved_url: resolved.stream_url,
                                            audio_url: resolved.audio_url,
                                            headers: resolved.headers,
                                            tier: target_tier,
                                        },
                                    )
                                    .await;
                                }
                            }
                        });
                    }
                }
            }
        }
    }

    async fn run_stats_tick(&self, client: &reqwest::Client, tick: u64, force_refresh: bool) {
        let (tick_show_id, sched_end) = {
            let s = self.show.read().await;
            (s.show_id.clone(), s.scheduled_end_at)
        };
        let now_utc = Utc::now();
        let configs: Vec<ChannelConfig> = self
            .channels
            .read()
            .await
            .values()
            .filter(|m| {
                m.config.enabled
                    && !crate::supervisor::is_channel_past_broadcast_end(
                        sched_end,
                        m.config.broadcast_delay_secs,
                        now_utc,
                    )
            })
            .map(|m| m.config.clone())
            .collect();
        if configs.is_empty() {
            return;
        }
        let tt_cache = self.tiktok_cache.read().await.clone();
        let chat_rates = self.chat_rates.read().await.clone();
        let twitch_gifts = self.twitch_gifts.read().await.clone();
        let bucket = floor_to_minute_utc(Utc::now());

        let msedge_path = self.cfg.read().await.extraction.msedge_path.clone();
        if let Some(msedge) = crate::ghost_browser::detect_msedge_path(&msedge_path) {
            let now = std::time::Instant::now();

            for ch in &configs {
                if ch.url.starts_with("sim://") {
                    continue;
                }
                let needs_mode_b = matches!(ch.platform, Platform::Bigo | Platform::Custom);
                if !needs_mode_b {
                    continue;
                }

                let stale = {
                    let cache = self.mode_b_cache.read().await;
                    cache
                        .get(&ch.id)
                        .map(|(_, ts)| now.duration_since(*ts) >= std::time::Duration::from_secs(45))
                        .unwrap_or(true)
                };
                if !stale {
                    continue;
                }

                let profile_dir = self.profiles_dir.join("mode_b_ephemeral");

                if let Ok(dom) = crate::ghost_browser::scrape_dom_stats_via_edge_cdp(
                    &msedge,
                    &profile_dir,
                    &ch.url,
                    ch.platform,
                    Arc::clone(&self.job_guard),
                )
                .await
                {
                    let mut extras = HashMap::new();
                    extras.insert("mode".into(), serde_json::json!("ghost_mode_b"));
                    let upd = ChannelStatsUpdate {
                        channel_id: ch.id.clone(),
                        ccv: dom
                            .ccv
                            .map(|v| TriStateMetric::value(v, 90.0))
                            .unwrap_or_else(|| TriStateMetric::unavailable("Mode B DOM viewer count unavailable")),
                        total_views: dom
                            .total_views
                            .map(|v| TriStateMetric::value(v, 90.0))
                            .unwrap_or_else(TriStateMetric::na),
                        likes: dom
                            .likes
                            .map(|v| TriStateMetric::value(v, 90.0))
                            .unwrap_or_else(TriStateMetric::na),
                        chat_rate_per_min: TriStateMetric::na(),
                        shares: TriStateMetric::na(),
                        gifts_count: TriStateMetric::na(),
                        extras,
                    };
                    if self.show.read().await.show_id != tick_show_id {
                        return;
                    }
                    self.mode_b_cache
                        .write()
                        .await
                        .insert(ch.id.clone(), (upd, std::time::Instant::now()));
                }
            }
        }

        let mode_b_map: HashMap<String, ChannelStatsUpdate> = self
            .mode_b_cache
            .read()
            .await
            .iter()
            .map(|(k, (v, _))| (k.clone(), v.clone()))
            .collect();

        let fb_cookies_path = self
            .profiles_dir
            .join(crate::resolver::auth_cookies_slug(Platform::Facebook));
        let fb_cookie_header =
            crate::stats::load_cookie_header_for_domain(&fb_cookies_path, "facebook.com");

        let stat_caches = PlatformStatsCaches {
            tiktok: &tt_cache,
            chat_rates: &chat_rates,
            twitch_gifts: &twitch_gifts,
            mode_b: &mode_b_map,
            facebook_cookie: fb_cookie_header.as_deref(),
        };
        // Sort deterministically by channel ID so each YouTube/Facebook channel gets a stable
        // stagger slot across the 60-second accounting cycle (6 x 10s ticks).
        let mut configs = configs;
        configs.sort_by(|a, b| a.id.cmp(&b.id));

        // Stagger heavy HTML scrapes across 6 ticks (once per 60s per channel, matching 1-min
        // accounting buckets) with max 2 concurrent fetches so 28+ YT/FB channels never create
        // synchronized 100+ Mbps burst spikes on the NIC or trigger false Governor shedding.
        use futures_util::stream::{self, StreamExt};
        let stat_caches_ref = &stat_caches;
        let chat_rates_ref = &chat_rates;
        let updates: Vec<(ChannelConfig, ChannelStatsUpdate)> = stream::iter(configs.into_iter().enumerate())
            .map(|(idx, ch)| async move {
                let channel_html_due = force_refresh || (tick % 6 == (idx as u64 % 6));
                let cached_heavy = if !channel_html_due
                    && !ch.url.starts_with("sim://")
                    && matches!(ch.platform, Platform::Youtube | Platform::Facebook)
                {
                    let map = self.channels.read().await;
                    map.get(&ch.id)
                        .filter(|m| {
                            m.ccv.status == MetricStatus::Value
                                && (ch.platform != Platform::Youtube
                                    || m.likes.status == MetricStatus::Value)
                        })
                        .map(|m| ChannelStatsUpdate {
                            channel_id: ch.id.clone(),
                            ccv: m.ccv.clone(),
                            total_views: m.total_views.clone(),
                            likes: m.likes.clone(),
                            chat_rate_per_min: chat_rates_ref
                                .get(&ch.id)
                                .copied()
                                .map(|v| TriStateMetric::value(v, 100.0))
                                .unwrap_or_else(|| m.chat_rate_per_min.clone()),
                            shares: m.shares.clone(),
                            gifts_count: m.gifts_count.clone(),
                            extras: HashMap::new(),
                        })
                } else {
                    None
                };

                let update = if let Some(cached) = cached_heavy {
                    cached
                } else {
                    collect_platform_stats(
                        client,
                        &ch.id,
                        &ch.url,
                        ch.platform,
                        tick,
                        stat_caches_ref,
                    )
                    .await
                };
                (ch, update)
            })
            .buffer_unordered(2)
            .collect()
            .await;

        if self.show.read().await.show_id != tick_show_id {
            return;
        }
        let mut new_samples = Vec::with_capacity(updates.len());
        {
            let mut map = self.channels.write().await;
            for (ch, update) in &updates {
                if let Some(m) = map.get_mut(&ch.id) {
                    m.ccv = update.ccv.clone();
                    m.total_views = update.total_views.clone();
                    m.likes = update.likes.clone();
                    m.chat_rate_per_min = update.chat_rate_per_min.clone();
                    m.shares = update.shares.clone();
                    m.gifts_count = update.gifts_count.clone();
                }
            }
        }
        for (ch, update) in updates {
            let sample = GridSample {
                bucket_utc: bucket,
                channel_id: ch.id,
                group_id: ch.group_id,
                platform: ch.platform,
                ccv: update.ccv.value.map(|v| v.round() as i64),
                ccv_status: update.ccv.status,
                source: update.ccv.source,
                views: update.total_views.value.map(|v| v.round() as i64),
                likes: update.likes.value.map(|v| v.round() as i64),
                chat_msgs: update.chat_rate_per_min.value.map(|v| v.round() as i64),
                shares: update.shares.value.map(|v| v.round() as i64),
                gifts: update.gifts_count.value.map(|v| v.round() as i64),
                coverage_pct: update.ccv.coverage_pct,
                extras_json: update.extras,
            };
            new_samples.push(sample.clone());
            self.db
                .enqueue(DbCommand::UpsertGridSample {
                    show_id: tick_show_id.clone(),
                    sample,
                })
                .await;
        }

        {
            let mut cache = self.grid_samples.write().await;
            for sample in new_samples {
                cache.insert((sample.bucket_utc, sample.channel_id.clone()), sample);
            }
        }
        self.recompute_live_accounting_totals().await;
    }

    pub async fn recompute_live_accounting_totals(&self) {
        let (show_channels, sched_start, sched_end) = {
            let s = self.show.read().await;
            (s.channels.clone(), s.scheduled_start_at, s.scheduled_end_at)
        };
        let samples: Vec<GridSample> = {
            let cache = self.grid_samples.read().await;
            cache
                .values()
                .filter(|s| {
                    sched_start.is_none_or(|st| s.bucket_utc >= st)
                        && sched_end.is_none_or(|en| s.bucket_utc <= en)
                })
                .cloned()
                .collect()
        };
        let overrides = self.overrides.read().await.clone();
        let merged = filter_samples_by_window(
            prepare_accounting_samples(
                &apply_overrides_to_samples(&samples, &overrides),
                &show_channels,
            ),
            sched_start,
            sched_end,
        );
        let sum = summarize_grid(&merged);
        *self.combined_pcv.write().await = sum.combined_pcv;
        *self.hours_watched.write().await = sum.hours_watched;
    }
}

#[cfg(test)]
mod tests {
    use super::{pick_shed_victim, ShedCandidate};
    use pgmwatch_core::models::FeedTier;

    #[test]
    fn test_pick_shed_victim_steps_down_master_to_simulcast_before_shedding_to_light() {
        let mut channels = vec![
            ShedCandidate {
                id: "yt-master-1".into(),
                configured_tier: FeedTier::Master,
                effective_tier: FeedTier::Master,
                rx_kbps: 6200.0,
                priority: 1,
            },
            ShedCandidate {
                id: "yt-master-2".into(),
                configured_tier: FeedTier::Master,
                effective_tier: FeedTier::Master,
                rx_kbps: 5800.0,
                priority: 2,
            },
            ShedCandidate {
                id: "fb-sim-1".into(),
                configured_tier: FeedTier::Simulcast,
                effective_tier: FeedTier::Simulcast,
                rx_kbps: 1500.0,
                priority: 3,
            },
        ];

        // Step 1: Highest-bitrate MASTER steps down to Simulcast (480p), NOT straight to Light.
        assert_eq!(
            pick_shed_victim(&channels),
            Some(("yt-master-1".into(), FeedTier::Simulcast))
        );
        channels[0].effective_tier = FeedTier::Simulcast;
        channels[0].rx_kbps = 1100.0;

        // Step 2: Second MASTER steps down to Simulcast BEFORE yt-master-1 or fb-sim-1 is shed to Light.
        assert_eq!(
            pick_shed_victim(&channels),
            Some(("yt-master-2".into(), FeedTier::Simulcast))
        );
        channels[1].effective_tier = FeedTier::Simulcast;
        channels[1].rx_kbps = 1100.0;

        // Step 3: Only after ALL MASTER feeds are stepped down to 480p, shed SIMULCAST-configured feeds to Light.
        assert_eq!(
            pick_shed_victim(&channels),
            Some(("fb-sim-1".into(), FeedTier::Light))
        );
        channels[2].effective_tier = FeedTier::Light;
        channels[2].rx_kbps = 64.0;

        // Step 4: Last resort — stepped-down MASTER feeds shed to Light.
        let last = pick_shed_victim(&channels);
        assert!(matches!(last, Some((ref id, FeedTier::Light)) if id == "yt-master-1" || id == "yt-master-2"));
    }
}
