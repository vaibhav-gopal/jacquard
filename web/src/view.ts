/** DOM and formatting helpers. */

type Child = Node | string | null | undefined | false;
type Attrs = Record<string, string | ((e: Event) => void) | undefined>;

/** An element: `on*` attributes become listeners, the rest attributes. */
export function h(tag: string, attrs: Attrs = {}, ...children: (Child | Child[])[]): HTMLElement {
  const el = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs)) {
    if (v === undefined) continue;
    if (typeof v === "function") el.addEventListener(k.slice(2), v);
    else el.setAttribute(k, v);
  }
  for (const c of children.flat()) {
    if (c === null || c === undefined || c === false) continue;
    el.append(typeof c === "string" ? document.createTextNode(c) : c);
  }
  return el;
}

/** `/nix/store/<hash>-<name>` → `<hash[0..8]>…-<name>`. */
export function shortPath(path: string | null | undefined): string {
  if (!path) return "—";
  const m = /^\/nix\/store\/([a-z0-9]{32})-(.*)$/.exec(path);
  return m ? `${m[1]!.slice(0, 8)}…-${m[2]}` : path;
}

/** Seconds since the epoch (a decimal string on the wire) → local time. */
export function when(secs: string | null | undefined): string {
  if (!secs) return "—";
  return new Date(Number(secs) * 1000).toLocaleString();
}

/** The command id of a pending typed-action event (`command:<id>`). */
export function pendingCommand(e: { kind: string; target: string; outcome: string }): string | undefined {
  if (e.kind !== "action" || e.outcome !== "pending") return undefined;
  return /^command:(\d+)$/.exec(e.target)?.[1];
}
