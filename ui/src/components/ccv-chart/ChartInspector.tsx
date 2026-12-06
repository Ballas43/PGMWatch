import { ReactNode, useEffect, useRef, useState } from "react";
import { Check, Copy, Pin, X } from "lucide-react";
import { GridPoint } from "../../types";
import { formatLocalHm } from "../../utils/time";
import { ChartSeries, MatchBand, RangeSummary } from "./chartUtils";

function SeriesRow({
  color,
  label,
  hidden,
  sansLabel,
  children,
}: {
  color: string;
  label: string;
  hidden: boolean;
  sansLabel?: boolean;
  children: ReactNode;
}) {
  return (
    <div
      className={`flex items-center justify-between gap-2 text-[11px] ${
        hidden ? "opacity-45" : ""
      }`}
    >
      <span className="flex min-w-0 items-center gap-1.5">
        <span
          className="inline-block h-2 w-2 shrink-0 rounded-full"
          style={{ backgroundColor: color }}
        />
        <span className={`truncate ${sansLabel ? "font-sans " : ""}text-[var(--text-secondary)]`}>
          {label}
        </span>
      </span>
      <span className="shrink-0 text-[var(--text-primary)]">{children}</span>
    </div>
  );
}

interface ChartInspectorProps {
  activePoint: GridPoint;
  activeMatch?: MatchBand;
  series: ChartSeries[];
  hiddenIds: Record<string, boolean>;
  isDragging: boolean;
  isShowingPinned: boolean;
  isShowingLatest: boolean;
}

export function ChartInspector({
  activePoint,
  activeMatch,
  series,
  hiddenIds,
  isDragging,
  isShowingPinned,
  isShowingLatest,
}: ChartInspectorProps) {
  const rows = series
    .map((s) => ({
      id: s.id,
      label: s.label,
      color: s.color,
      value: s.getValue(activePoint),
      hidden: Boolean(hiddenIds[s.id]),
    }))
    .sort((a, b) => b.value - a.value);

  const nonZeroRows = rows.filter((r) => r.value > 0);
  const zeroRowCount = rows.length - nonZeroRows.length;

  return (
    <div className="rounded-lg border border-[var(--border-hairline)] bg-[var(--bg-raised)] px-3.5 py-2.5 text-xs">
      <div className="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--border-hairline)]/70 pb-2 font-mono-tabular">
        <div className="flex flex-wrap items-center gap-2">
          <span className="font-semibold text-[var(--text-primary)]">
            {formatLocalHm(activePoint.bucket_utc)}
          </span>
          <span className="text-[var(--text-muted)]">·</span>
          <span className="text-[var(--text-secondary)]">
            Combined{" "}
            <strong className="text-sm text-[var(--text-primary)]">
              {activePoint.combined_ccv.toLocaleString()}
            </strong>
          </span>
          {activeMatch && (
            <span className="rounded border border-[var(--accent)]/40 bg-[var(--accent-soft)] px-2 py-0.5 text-[10.5px] font-medium text-[var(--accent-text)]">
              {activeMatch.label}
            </span>
          )}
        </div>
        <div className="flex items-center gap-1.5 text-[10.5px] text-[var(--text-muted)]">
          {isDragging ? (
            <span>Scrubbing · release to pin</span>
          ) : isShowingPinned ? (
            <span className="inline-flex items-center gap-1 rounded border border-[var(--accent)]/40 bg-[var(--accent-soft)]/70 px-1.5 py-0.5 text-[var(--accent-text)]">
              <Pin size={10} strokeWidth={2} aria-hidden="true" />
              <span>Pinned · drag or click chart to move</span>
            </span>
          ) : isShowingLatest ? (
            <span>Latest interval · click or drag chart to pin</span>
          ) : (
            <span>Hovering · click to pin</span>
          )}
        </div>
      </div>

      {nonZeroRows.length > 0 ? (
        <div className="mt-2 grid grid-cols-1 gap-x-4 gap-y-1.5 font-mono-tabular sm:grid-cols-2 xl:grid-cols-3">
          {nonZeroRows.map((row) => {
            const pct =
              activePoint.combined_ccv > 0
                ? (row.value / activePoint.combined_ccv) * 100
                : 0;
            return (
              <SeriesRow key={row.id} color={row.color} label={row.label} hidden={row.hidden}>
                {row.value.toLocaleString()}{" "}
                <span className="text-[10px] text-[var(--text-muted)]">({pct.toFixed(0)}%)</span>
              </SeriesRow>
            );
          })}
        </div>
      ) : (
        <div className="mt-2 text-[11px] text-[var(--text-muted)]">
          No active viewer counts recorded at this interval.
        </div>
      )}
      {zeroRowCount > 0 && nonZeroRows.length > 0 && (
        <div className="mt-1.5 text-[10.5px] text-[var(--text-muted)]">
          + {zeroRowCount} {zeroRowCount === 1 ? "stream" : "streams"} at 0 viewers
        </div>
      )}
    </div>
  );
}

interface RangeInspectorProps {
  summary: RangeSummary;
  hiddenIds: Record<string, boolean>;
  onClear: () => void;
}

export function RangeInspector({ summary, hiddenIds, onClear }: RangeInspectorProps) {
  const [copied, setCopied] = useState(false);
  const copyTimerRef = useRef<number | null>(null);

  useEffect(() => {
    return () => {
      if (copyTimerRef.current !== null) {
        window.clearTimeout(copyTimerRef.current);
      }
    };
  }, []);

  const handleCopy = () => {
    const lines = [
      `Period: ${formatLocalHm(summary.startUtc)} – ${formatLocalHm(summary.endUtc)} (${summary.minutes} min)`,
      `Peak CCV: ${summary.peakCcv.toLocaleString()} (${formatLocalHm(summary.peakUtc)})`,
      `Avg CCV: ${summary.avgCcv.toLocaleString()}`,
      `Hours Watched: ${summary.hoursWatched.toFixed(1)}`,
      ...summary.seriesStats.map(
        (s) =>
          `  - ${s.label}: Peak ${s.peak.toLocaleString()} | Avg ${s.avg.toLocaleString()} | HW ${s.hoursWatched.toFixed(1)}`
      ),
    ];
    if (!navigator.clipboard?.writeText) return;
    navigator.clipboard
      .writeText(lines.join("\n"))
      .then(() => {
        setCopied(true);
        if (copyTimerRef.current !== null) {
          window.clearTimeout(copyTimerRef.current);
        }
        copyTimerRef.current = window.setTimeout(() => {
          setCopied(false);
          copyTimerRef.current = null;
        }, 2000);
      })
      .catch(() => {});
  };

  return (
    <div className="rounded-lg border border-[var(--accent)]/40 bg-[var(--bg-raised)] px-3.5 py-2.5 text-xs">
      <div className="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--border-hairline)]/70 pb-2 font-mono-tabular">
        <div className="flex flex-wrap items-center gap-2">
          <span className="rounded border border-[var(--accent)]/40 bg-[var(--accent-soft)]/70 px-1.5 py-0.5 text-[10.5px] font-medium text-[var(--accent-text)]">
            Selected Period
          </span>
          <span className="font-semibold text-[var(--text-primary)]">
            {formatLocalHm(summary.startUtc)} – {formatLocalHm(summary.endUtc)}
          </span>
          <span className="text-[var(--text-muted)]">({summary.minutes} min)</span>
        </div>
        <div className="flex items-center gap-1.5 text-[11px]">
          <button
            type="button"
            onClick={handleCopy}
            className="inline-flex items-center gap-1 rounded border border-[var(--border-hairline)] bg-[var(--bg-card)] px-2 py-0.5 text-[var(--text-secondary)] hover:border-[var(--border-strong)] hover:text-[var(--text-primary)]"
          >
            {copied ? <Check size={11} strokeWidth={2} /> : <Copy size={11} strokeWidth={1.75} />}
            <span>{copied ? "Copied" : "Copy"}</span>
          </button>
          <button
            type="button"
            onClick={onClear}
            className="inline-flex items-center gap-1 rounded border border-[var(--border-hairline)] bg-[var(--bg-card)] px-2 py-0.5 text-[var(--text-secondary)] hover:border-[var(--border-strong)] hover:text-[var(--text-primary)]"
          >
            <X size={11} strokeWidth={2} />
            <span>Clear</span>
          </button>
        </div>
      </div>

      <div className="mt-2.5 grid grid-cols-3 gap-2 font-mono-tabular">
        <div className="rounded-md border border-[var(--border-hairline)]/70 bg-[var(--bg-card)] px-2.5 py-1.5">
          <div className="text-[10px] text-[var(--text-muted)]">Peak CCV</div>
          <div className="text-sm font-semibold text-[var(--text-primary)]">
            {summary.peakCcv.toLocaleString()}
          </div>
          <div className="text-[10px] text-[var(--text-muted)]">
            at {formatLocalHm(summary.peakUtc)}
          </div>
        </div>
        <div className="rounded-md border border-[var(--border-hairline)]/70 bg-[var(--bg-card)] px-2.5 py-1.5">
          <div className="text-[10px] text-[var(--text-muted)]">Average CCV</div>
          <div className="text-sm font-semibold text-[var(--text-primary)]">
            {summary.avgCcv.toLocaleString()}
          </div>
          <div className="text-[10px] text-[var(--text-muted)]">
            {summary.minutes} intervals
          </div>
        </div>
        <div className="rounded-md border border-[var(--border-hairline)]/70 bg-[var(--bg-card)] px-2.5 py-1.5">
          <div className="text-[10px] text-[var(--text-muted)]">Hours Watched</div>
          <div className="text-sm font-semibold text-[var(--text-primary)]">
            {summary.hoursWatched.toFixed(1)}
          </div>
          <div className="text-[10px] text-[var(--text-muted)]">viewer-hours</div>
        </div>
      </div>

      {summary.seriesStats.length > 0 && (
        <div className="mt-2.5 grid grid-cols-1 gap-x-4 gap-y-1.5 border-t border-[var(--border-hairline)]/50 pt-2 font-mono-tabular sm:grid-cols-2 xl:grid-cols-3">
          {summary.seriesStats.map((row) => (
            <SeriesRow
              key={row.id}
              color={row.color}
              label={row.label}
              hidden={Boolean(hiddenIds[row.id])}
              sansLabel
            >
              {row.peak.toLocaleString()}
              <span className="ml-1 text-[10px] text-[var(--text-muted)]">
                avg {row.avg.toLocaleString()} · {row.hoursWatched.toFixed(1)}h
              </span>
            </SeriesRow>
          ))}
        </div>
      )}
    </div>
  );
}
