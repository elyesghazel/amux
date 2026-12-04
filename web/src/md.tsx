// Markdown for agent replies: parsed by markdown.ts, rendered here.
// Renders markdown.ts's tree as React elements. Every string ends up as a
// text node; nothing here sets HTML. Links open in a new tab without the
// opener or a referrer.

import { type ReactNode, memo } from "react";
import { type Block, type Inline, parse } from "./markdown";
import { WidgetView } from "./widget-view";
import { WIDGET_LANG, parseWidget } from "./widgets";

function spans(nodes: Inline[]): ReactNode[] {
  return nodes.map((n, i) => {
    switch (n.t) {
      case "text":
        return n.v;
      case "code":
        return <code key={i}>{n.v}</code>;
      case "strong":
        return <strong key={i}>{spans(n.c)}</strong>;
      case "em":
        return <em key={i}>{spans(n.c)}</em>;
      case "del":
        return <del key={i}>{spans(n.c)}</del>;
      case "link":
        return (
          <a key={i} href={n.href} title={n.href} target="_blank" rel="noopener noreferrer">
            {spans(n.c)}
          </a>
        );
    }
  });
}

function blocks(nodes: Block[]): ReactNode[] {
  return nodes.map((b, i) => {
    switch (b.t) {
      case "p":
        return <p key={i}>{spans(b.c)}</p>;
      case "h": {
        const H = `h${Math.min(b.level + 2, 6)}` as "h3";
        return <H key={i}>{spans(b.c)}</H>;
      }
      case "code": {
        // An agent's inline widget (#37): data only, checked by widgets.ts.
        const parsed = b.lang === WIDGET_LANG ? parseWidget(b.v) : null;
        if (parsed && "widget" in parsed) return <WidgetView key={i} widget={parsed.widget} />;
        return (
          <div key={i} className="md-code">
            {b.lang && <span className="md-lang">{b.lang}</span>}
            <pre>
              <code>{b.v}</code>
            </pre>
            {parsed && "error" in parsed && <span className="md-note faint">Widget not shown: {parsed.error}</span>}
          </div>
        );
      }
      case "quote":
        return <blockquote key={i}>{blocks(b.c)}</blockquote>;
      case "list": {
        const items = b.items.map((it, j) => <li key={j}>{blocks(it)}</li>);
        return b.ordered ? (
          <ol key={i} start={b.start}>
            {items}
          </ol>
        ) : (
          <ul key={i}>{items}</ul>
        );
      }
      case "table":
        return (
          <div key={i} className="md-table">
            <table>
              <thead>
                <tr>
                  {b.head.map((c, j) => (
                    <th key={j}>{spans(c)}</th>
                  ))}
                </tr>
              </thead>
              <tbody>
                {b.rows.map((r, j) => (
                  <tr key={j}>
                    {r.map((c, k) => (
                      <td key={k}>{spans(c)}</td>
                    ))}
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        );
      case "hr":
        return <hr key={i} />;
    }
  });
}

// Memoised: the working timer re-renders the chat every second, and old
// replies must not be parsed again each time.
export const Markdown = memo(function Markdown({ text }: { text: string }) {
  return <>{blocks(parse(text))}</>;
});
