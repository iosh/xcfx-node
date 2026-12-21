import type { MarkdownRenderer } from "vocs";

export function EpochTimeline() {
  const axisY = 122;

  const nodes = [
    {
      x: 72,
      epoch: "0",
      core: "latest_checkpoint",
      sub: "era = 20,000",
      color: "var(--vocs-color-success)",
      anchor: "start" as const,
      labelX: 56,
    },
    {
      x: 248,
      epoch: "7",
      core: "latest_finalized",
      sub: 'eSpace: "finalized"',
      color: "var(--vocs-color-success)",
      anchor: "middle" as const,
      labelX: 248,
    },
    {
      x: 398,
      epoch: "9",
      core: "latest_confirmed",
      sub: 'eSpace: "safe"',
      color: "var(--vocs-color-info)",
      anchor: "middle" as const,
      labelX: 398,
    },
    {
      x: 548,
      epoch: "11",
      core: "latest_state",
      sub: 'eSpace: "latest"',
      color: "var(--vocs-color-info)",
      anchor: "middle" as const,
      labelX: 548,
    },
    {
      x: 698,
      epoch: "15",
      core: "latest_mined",
      sub: "chain tip",
      color: "var(--vocs-color-warning)",
      anchor: "end" as const,
      labelX: 714,
    },
  ];

  // Intermediate tick positions:
  // 7..9 (span 150, 2 epochs) -> epoch 8 at 323
  // 9..11 (span 150, 2 epochs) -> epoch 10 at 473
  // 11..15 (span 150, 4 epochs) -> epochs 12, 13, 14 at 585.5, 623, 660.5
  const minorTicks = [
    { x: 323, color: "var(--vocs-color-info)" },
    { x: 473, color: "var(--vocs-color-info)" },
    { x: 585.5, color: "var(--vocs-color-warning)" },
    { x: 623, color: "var(--vocs-color-warning)" },
    { x: 660.5, color: "var(--vocs-color-warning)" },
  ];

  return (
    <figure
      style={{
        margin: "1.5rem 0",
        borderRadius: "0.75rem",
        border: "1px solid var(--vocs-border-color-primary)",
        backgroundColor: "var(--vocs-background-color-surface)",
        overflow: "hidden",
      }}
    >
      <figcaption
        style={{
          display: "flex",
          flexWrap: "wrap",
          alignItems: "center",
          justifyContent: "space-between",
          gap: "0.5rem",
          padding: "0.625rem 1rem",
          borderBottom: "1px solid var(--vocs-border-color-primary)",
          fontSize: "0.8125rem",
          fontFamily: "var(--vocs-font-sans)",
          color: "var(--vocs-text-color-secondary)",
        }}
      >
        <span
          style={{
            fontWeight: 600,
            color: "var(--vocs-text-color-heading)",
          }}
        >
          Epoch timeline &amp; reorg boundary
        </span>
        <span
          style={{
            fontFamily: "var(--vocs-font-mono)",
            fontSize: "0.75rem",
            color: "var(--vocs-text-color-muted)",
          }}
        >
          confirmedDepth: 2 · finalizedDepth: 4 · 15 mined
        </span>
      </figcaption>

      <div style={{ padding: "1rem 1rem 0.875rem" }}>
        <svg
          viewBox="0 0 760 302"
          width="100%"
          role="img"
          aria-label="Conflux epoch timeline after mining 15 epochs with confirmedDepth 2 and finalizedDepth 4: latest_checkpoint at 0, latest_finalized (reorg boundary) at 7, latest_confirmed at 9, latest_state at 11, and latest_mined at 15."
          style={{
            display: "block",
            height: "auto",
            overflow: "visible",
            fontFamily: "var(--vocs-font-sans)",
          }}
        >
          {/* Reorg boundary pill badge above epoch 7 */}
          <rect
            x="170"
            y="4"
            width="156"
            height="22"
            rx="11"
            fill="var(--vocs-background-color-success-tint)"
            stroke="var(--vocs-border-color-success-tint)"
          />
          <text
            x="248"
            y="18.5"
            textAnchor="middle"
            fontSize="10.5"
            fontWeight="600"
            fill="var(--vocs-color-success)"
          >
            Reorg boundary · epoch 7
          </text>

          {/* Split vertical guide line so it never collides with node labels */}
          <line
            x1="248"
            y1="26"
            x2="248"
            y2="92"
            stroke="var(--vocs-color-success)"
            strokeWidth="1.25"
            strokeDasharray="3 3"
            opacity="0.75"
          />
          <line
            x1="248"
            y1="176"
            x2="248"
            y2="280"
            stroke="var(--vocs-color-success)"
            strokeWidth="1.25"
            strokeDasharray="3 3"
            opacity="0.55"
          />

          {/* Zone bands aligned to the timeline segments */}
          <rect
            x="72"
            y="44"
            width="172"
            height="30"
            rx="6"
            fill="var(--vocs-background-color-success-tint)"
            stroke="var(--vocs-border-color-success-tint)"
          />
          <text
            x="158"
            y="63"
            textAnchor="middle"
            fontSize="11.5"
            fontWeight="600"
            fill="var(--vocs-color-success)"
          >
            Finalized (immutable)
          </text>

          <rect
            x="252"
            y="44"
            width="292"
            height="30"
            rx="6"
            fill="var(--vocs-background-color-info-tint)"
            stroke="var(--vocs-border-color-info-tint)"
          />
          <text
            x="398"
            y="63"
            textAnchor="middle"
            fontSize="11.5"
            fontWeight="600"
            fill="var(--vocs-color-info)"
          >
            Executed &amp; queryable
          </text>

          <rect
            x="552"
            y="44"
            width="146"
            height="30"
            rx="6"
            fill="var(--vocs-background-color-warning-tint)"
            stroke="var(--vocs-border-color-warning-tint)"
          />
          <text
            x="625"
            y="63"
            textAnchor="middle"
            fontSize="11.5"
            fontWeight="600"
            fill="var(--vocs-color-warning)"
          >
            Deferred (4 epochs)
          </text>

          {/* Timeline axis segments (0..7 collapsed with subtle ellipsis gap) */}
          <line
            x1="72"
            y1={axisY}
            x2="144"
            y2={axisY}
            stroke="var(--vocs-color-success)"
            strokeWidth="3"
            strokeLinecap="round"
          />
          <circle cx="154" cy={axisY} r="1.5" fill="var(--vocs-color-success)" opacity="0.6" />
          <circle cx="161" cy={axisY} r="1.5" fill="var(--vocs-color-success)" opacity="0.6" />
          <circle cx="168" cy={axisY} r="1.5" fill="var(--vocs-color-success)" opacity="0.6" />
          <line
            x1="178"
            y1={axisY}
            x2="248"
            y2={axisY}
            stroke="var(--vocs-color-success)"
            strokeWidth="3"
            strokeLinecap="round"
          />
          <line
            x1="248"
            y1={axisY}
            x2="548"
            y2={axisY}
            stroke="var(--vocs-color-info)"
            strokeWidth="3"
          />
          <line
            x1="548"
            y1={axisY}
            x2="698"
            y2={axisY}
            stroke="var(--vocs-color-warning)"
            strokeWidth="3"
            strokeLinecap="round"
          />

          {/* Subtle intermediate epoch ticks */}
          {minorTicks.map((tick) => (
            <line
              key={tick.x}
              x1={tick.x}
              y1={axisY - 4}
              x2={tick.x}
              y2={axisY + 4}
              stroke={tick.color}
              strokeWidth="1.5"
              opacity="0.45"
            />
          ))}

          {/* Primary epoch nodes & labels */}
          {nodes.map((node) => (
            <g key={node.core}>
              <text
                x={node.x}
                y={axisY - 15}
                textAnchor="middle"
                fontSize="12"
                fontWeight="700"
                fontFamily="var(--vocs-font-mono)"
                fill="var(--vocs-text-color-heading)"
              >
                {node.epoch}
              </text>
              <circle
                cx={node.x}
                cy={axisY}
                r="6.5"
                fill="var(--vocs-background-color-primary)"
                stroke={node.color}
                strokeWidth="3"
              />
              <text
                x={node.labelX}
                y={axisY + 27}
                textAnchor={node.anchor}
                fontSize="12"
                fontWeight="600"
                fontFamily="var(--vocs-font-mono)"
                fill="var(--vocs-text-color-heading)"
              >
                {node.core}
              </text>
              <text
                x={node.labelX}
                y={axisY + 44}
                textAnchor={node.anchor}
                fontSize="11"
                fill="var(--vocs-text-color-muted)"
              >
                {node.sub}
              </text>
            </g>
          ))}

          {/* Bracket row 1: confirmedDepth = 2 (9 <-> 11) and deferred gap (11 <-> 15) */}
          <path
            d="M 398 184 v 8 H 548 v -8"
            fill="none"
            stroke="var(--vocs-color-info)"
            strokeWidth="1.25"
            opacity="0.85"
          />
          <text
            x="473"
            y="208"
            textAnchor="middle"
            fontSize="11"
            fontFamily="var(--vocs-font-mono)"
            fill="var(--vocs-text-color-secondary)"
          >
            confirmedDepth = 2
          </text>

          <path
            d="M 548 184 v 8 H 698 v -8"
            fill="none"
            stroke="var(--vocs-color-warning)"
            strokeWidth="1.25"
            opacity="0.85"
          />
          <text
            x="623"
            y="208"
            textAnchor="middle"
            fontSize="11"
            fill="var(--vocs-text-color-secondary)"
          >
            4-epoch deferred gap
          </text>

          {/* Bracket row 2: finalizedDepth = 4 / max rollback = 4 (7 <-> 11) */}
          <path
            d="M 248 224 v 8 H 548 v -8"
            fill="none"
            stroke="var(--vocs-color-info)"
            strokeWidth="1.25"
            opacity="0.85"
          />
          <text
            x="398"
            y="248"
            textAnchor="middle"
            fontSize="11"
            fill="var(--vocs-text-color-secondary)"
          >
            <tspan fontFamily="var(--vocs-font-mono)">finalizedDepth = 4</tspan>
            {"  ·  "}max{" "}
            <tspan fontFamily="var(--vocs-font-mono)">xcfx_rollback</tspan>{" "}
            depth = 4
          </text>

          {/* Bracket row 3: max reorg = 8 (7 <-> 15) */}
          <path
            d="M 248 264 v 8 H 698 v -8"
            fill="none"
            stroke="var(--vocs-text-color-muted)"
            strokeWidth="1.25"
            opacity="0.8"
          />
          <text
            x="473"
            y="288"
            textAnchor="middle"
            fontSize="11"
            fill="var(--vocs-text-color-secondary)"
          >
            max <tspan fontFamily="var(--vocs-font-mono)">xcfx_reorg</tspan>{" "}
            depth = 8 (fork point ≥ 7, keeps{" "}
            <tspan fontFamily="var(--vocs-font-mono)">latest_state</tspan> = 11)
          </text>
        </svg>
      </div>
    </figure>
  );
}

const renderEpochTimeline: MarkdownRenderer = () =>
  [
    "**Example timeline** (`confirmedDepth: 2`, `finalizedDepth: 4`, 15 mined epochs):",
    "",
    "- `epoch 0` — `latest_checkpoint` (`era = 20,000`, finalized / immutable)",
    "- `epoch 7` — `latest_finalized` (eSpace `finalized`, **reorg boundary**, immutable)",
    "- `epoch 9` — `latest_confirmed` (eSpace `safe`, executed & queryable, `confirmedDepth = 2` behind `latest_state`)",
    "- `epoch 11` — `latest_state` (eSpace `latest`, executed & queryable, 4-epoch deferred gap behind `latest_mined`)",
    "- `epoch 15` — `latest_mined` (chain tip, deferred execution)",
    "- Max `xcfx_rollback` depth = `4` (`11 - 7`); max `xcfx_reorg` depth = `8` (`15 - 7`, fork point `>= 7`, keeps `latest_state = 11`).",
  ].join("\n");

export const markdown = {
  EpochTimeline: renderEpochTimeline,
};
