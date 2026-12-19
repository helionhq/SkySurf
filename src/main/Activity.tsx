import { useState } from "react";
import { api } from "../shared/api";
import { STATUS_LABEL, duration, timeAgo } from "../shared/format";
import { Icon } from "../shared/icons";
import type { HistoryEntry } from "../shared/types";
import type { LiveRun } from "./App";
import { Button } from "./ui";

export function Activity({ history, live }: { history: HistoryEntry[]; live: LiveRun | null }) {
  const [open, setOpen] = useState<string | null>(null);
  const [showIgnored, setShowIgnored] = useState(false);
  const items = history.filter((h) => showIgnored || h.status !== "ignored");
  const ignoredCount = history.length - history.filter((h) => h.status !== "ignored").length;

  return (
    <div className="page">
      <div className="page-head">
        <div>
          <h1>Activity</h1>
          <p className="muted">Everything Skysurf has done, newest first.</p>
        </div>
        {history.length > 0 && (
          <Button variant="ghost" icon="trash" onClick={() => api.clearHistory()}>
            Clear
          </Button>
        )}
      </div>

      {live && (
        <div className="live-card">
          <span className="spinner" />
          <div>
            <div className="live-title">{live.command}</div>
            <div className="muted small">
              {live.label} · step {live.steps}
            </div>
          </div>
          <button className="btn danger" onClick={() => api.stop()}>
            Stop
          </button>
        </div>
      )}

      {items.length === 0 && !live ? (
        <div className="empty">
          <Icon name="activity" size={28} />
          <div>No tasks yet</div>
          <div className="muted small">Tasks you run will show up here with every step taken.</div>
        </div>
      ) : (
        <div className="activity-list">
          {items.map((h) => {
            const expanded = open === h.id;
            return (
              <div key={h.id} className={`activity-item ${expanded ? "open" : ""}`}>
                <button className="activity-head" onClick={() => setOpen(expanded ? null : h.id)}>
                  <span className={`status-pill ${h.status}`}>{STATUS_LABEL[h.status] ?? h.status}</span>
                  <span className="activity-cmd">
                    {h.source === "voice" && <Icon name="mic" size={13} />} {h.command}
                  </span>
                  <span className="muted small nowrap">{timeAgo(h.started_at)}</span>
                  <Icon name={expanded ? "chevronDown" : "chevronRight"} size={15} />
                </button>
                {expanded && (
                  <div className="activity-body">
                    {h.summary && <div className="activity-summary">{h.summary}</div>}
                    {h.steps.length > 0 && (
                      <ol className="steps">
                        {h.steps.map((s, i) => (
                          <li key={i}>{s}</li>
                        ))}
                      </ol>
                    )}
                    <div className="activity-meta muted small">
                      {duration(h.duration_ms)} · {h.steps.length} action{h.steps.length === 1 ? "" : "s"} · {h.model} · {new Date(h.started_at).toLocaleString()}
                    </div>
                  </div>
                )}
              </div>
            );
          })}
        </div>
      )}
      {ignoredCount > 0 && (
        <button className="text-btn ignored-toggle" onClick={() => setShowIgnored((s) => !s)}>
          {showIgnored ? "Hide" : "Show"} {ignoredCount} ignored background {ignoredCount === 1 ? "utterance" : "utterances"}
        </button>
      )}
    </div>
  );
}
