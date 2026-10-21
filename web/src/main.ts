/**
 * The Jacquard dashboard (DESIGN.md §17): fleet grid, releases with
 * diffs, approvals, audit log and app detail, over the generated client.
 * Views re-render when an audit event arrives.
 */

import { DashboardClient } from "./gen/client";
import type { ActionResult, Caller, Event, ReleaseDetail } from "./gen/types";
import { HttpTransport } from "./transport";
import { h, pendingCommand, shortPath, when } from "./view";

const api = new DashboardClient(new HttpTransport());
const main = document.getElementById("main")!;
const banner = document.getElementById("banner")!;
const whoEl = document.getElementById("who")!;
let me: Caller = { login: null, machine: null, admin: false };

function show(text: string, kind: "ok" | "error"): void {
  banner.replaceChildren(h("div", { class: `banner ${kind}` }, text));
}

/** Run a typed action and report its outcome; re-render after. */
async function act(label: string, run: () => Promise<ActionResult>): Promise<void> {
  show(`${label}…`, "ok");
  try {
    const r = await run();
    show(`${label}: ${r.detail}`, r.ok ? "ok" : "error");
    if (r.output) main.prepend(h("pre", { class: "output" }, r.output));
  } catch (e) {
    show(`${label}: ${e instanceof Error ? e.message : String(e)}`, "error");
  }
}

function button(label: string, onclick: () => void, enabled = me.admin): HTMLElement {
  return h("button", enabled ? { onclick } : { disabled: "", title: "admins only" }, label);
}

function badge(text: string | null | undefined): HTMLElement {
  return h("span", { class: `badge ${text ?? "none"}` }, text ?? "—");
}

function table(head: string[], rows: (Node | string)[][]): HTMLElement {
  return h(
    "table",
    {},
    h("thead", {}, h("tr", {}, head.map((c) => h("th", {}, c)))),
    h("tbody", {}, rows.map((r) => h("tr", {}, r.map((c) => h("td", {}, c))))),
  );
}

async function fleet(): Promise<Node[]> {
  const f = await api.fleet({});
  if (f.machines.length === 0) return [h("p", {}, "No machines yet.")];
  return f.machines.map((m) =>
    h(
      "section",
      { class: "card" },
      h(
        "h2",
        {},
        m.machine,
        " ",
        badge(m.reported ? (m.reported.healthy ? "healthy" : "failed") : "unreported"),
      ),
      h(
        "p",
        { class: "meta" },
        `desired: release ${m.release ?? "—"} · reported: release ${m.reported?.release ?? "—"} at ${when(m.reported?.reportedAt)}`,
        m.pending ? h("a", { href: `#/releases/${m.pending}` }, ` · release ${m.pending} awaits approval`) : null,
      ),
      table(
        ["unit", "kind", "desired", "current", "outcome", "detail"],
        m.units.map((u) => [
          u.kind === "app"
            ? h("a", { href: `#/app/${m.machine}/${u.id.replace(/^app:/, "")}` }, u.id)
            : u.id,
          u.kind,
          h("code", {}, shortPath(u.desired)),
          h("code", { class: u.current === u.desired ? "same" : "differs" }, shortPath(u.current)),
          badge(u.outcome),
          u.detail,
        ]),
      ),
    ),
  );
}

async function releases(): Promise<Node[]> {
  const s = await api.status({});
  return [
    table(
      ["release", "created", "trigger", "source"],
      s.releases.map((r) => [
        h("a", { href: `#/releases/${r.id}` }, r.id),
        when(r.createdAt),
        r.trigger,
        h("code", {}, r.source ?? "—"),
      ]),
    ),
  ];
}

function approveButton(release: string, machine: string): HTMLElement {
  return button("approve", () =>
    act(`approve ${machine} for release ${release}`, () => api.approve({ release, machines: [machine] })),
  );
}

async function release(id: string): Promise<Node[]> {
  const d: ReleaseDetail = await api.releaseDetail({ id });
  const r = d.release;
  const machines = [...new Set(d.changes.map((c) => c.machine))];
  return [
    h("h2", {}, `Release ${r.id}`),
    h(
      "p",
      { class: "meta" },
      `${r.trigger} · ${when(r.createdAt)} · source ${r.source ?? "—"}`,
      d.previous ? ` · previous: release ${d.previous.id} (${d.previous.source ?? d.previous.trigger})` : "",
    ),
    h("h3", {}, "Changes"),
    d.changes.length
      ? table(
          ["machine", "unit", "from", "to"],
          d.changes.map((c) => [c.machine, c.unit, h("code", {}, shortPath(c.from)), h("code", {}, shortPath(c.to))]),
        )
      : h("p", {}, "No unit changed."),
    h("h3", {}, "Rollout"),
    d.rollouts.length
      ? table(
          ["machine", "state", "mode", "wave", ""],
          d.rollouts.map((a) => [
            a.machine,
            badge(a.state),
            a.mode,
            String(a.wave),
            a.state === "pending" ? approveButton(a.release, a.machine) : "",
          ]),
        )
      : h("p", {}, "No machine in this release."),
    h("h3", {}, "Roll back to this release"),
    h(
      "p",
      {},
      button("every machine", () =>
        act(`rollback to release ${r.id}`, () => api.rollback({ release: r.id })),
      ),
      ...machines.map((m) =>
        button(m, () => act(`rollback ${m} to release ${r.id}`, () => api.rollback({ release: r.id, machine: m }))),
      ),
    ),
  ];
}

async function approvals(): Promise<Node[]> {
  // Gated machines first: what waits for an admin.
  const all = await api.rollouts({});
  const list = [...all.filter((a) => a.state === "pending"), ...all.filter((a) => a.state !== "pending")];
  if (list.length === 0) return [h("p", {}, "No rollouts yet.")];
  return [
    table(
      ["release", "machine", "state", "mode", "wave", "when", ""],
      list.map((a) => [
        h("a", { href: `#/releases/${a.release}` }, a.release),
        a.machine,
        badge(a.state),
        a.mode,
        String(a.wave),
        when(a.at),
        a.state === "pending" ? approveButton(a.release, a.machine) : "",
      ]),
    ),
  ];
}

function eventRow(e: Event): (Node | string)[] {
  const command = pendingCommand(e);
  return [
    e.id,
    when(e.at),
    e.kind,
    e.actor,
    e.target,
    badge(e.outcome),
    h(
      "span",
      {},
      e.detail,
      command ? button("cancel", () => act(`cancel command ${command}`, () => api.cancel({ command }))) : null,
    ),
  ];
}

async function audit(): Promise<Node[]> {
  const s = await api.status({});
  return [table(["#", "when", "kind", "actor", "target", "outcome", "detail"], s.events.map(eventRow))];
}

async function app(machine: string, name: string): Promise<Node[]> {
  const a = await api.app({ machine, app: name });
  const routes = (a.routes as { expose: string; service?: string; path?: string; target: string }[]) ?? [];
  const health = (a.health as Record<string, unknown>[]) ?? [];
  const lines = h("input", { type: "number", value: "200", min: "1", max: "2000" }) as HTMLInputElement;
  return [
    h("h2", {}, `${a.unit} on ${machine}`),
    h("p", { class: "meta" }, `runtime ${a.runtime} · `, h("code", {}, shortPath(a.desired))),
    h("h3", {}, "Routes"),
    routes.length
      ? table(
          ["expose", "service", "path", "target"],
          routes.map((r) => [r.expose, r.service ?? "—", r.path ?? "—", h("code", {}, r.target)]),
        )
      : h("p", {}, "No routes."),
    h("h3", {}, "Health"),
    health.length ? h("ul", {}, health.map((c) => h("li", {}, h("code", {}, JSON.stringify(c))))) : h("p", {}, "No probes."),
    h("h3", {}, "Actions"),
    h(
      "p",
      {},
      button("restart", () => act(`restart ${a.unit}`, () => api.restartApp({ machine, app: name }))),
      button("re-run health", () =>
        act(`health of ${a.unit}`, () => api.rerunHealth({ machine, unit: a.unit })),
      ),
      button("logs", () =>
        act(`logs of ${a.unit}`, () =>
          api.unitLogs({ machine, unit: a.unit, lines: Number(lines.value) || 200 }),
        ),
      ),
      " lines ",
      lines,
    ),
  ];
}

async function render(): Promise<void> {
  const parts = location.hash.replace(/^#\/?/, "").split("/").map(decodeURIComponent);
  for (const a of document.querySelectorAll("nav a")) {
    a.classList.toggle("active", a.getAttribute("href") === `#/${parts[0] ?? ""}`);
  }
  try {
    const nodes = await (parts[0] === "releases" && parts[1]
      ? release(parts[1])
      : parts[0] === "releases"
        ? releases()
        : parts[0] === "approvals"
          ? approvals()
          : parts[0] === "audit"
            ? audit()
            : parts[0] === "app" && parts[1] && parts[2]
              ? app(parts[1], parts[2])
              : fleet());
    main.replaceChildren(...nodes);
  } catch (e) {
    main.replaceChildren(h("p", { class: "banner error" }, e instanceof Error ? e.message : String(e)));
  }
}

let pending: ReturnType<typeof setTimeout> | undefined;
api.onAudit(() => {
  clearTimeout(pending);
  pending = setTimeout(() => void render(), 400);
});
window.addEventListener("hashchange", () => void render());

api
  .whoami({})
  .then((c) => {
    me = c;
    whoEl.textContent = `${c.login ?? c.machine ?? "local"}${c.admin ? " (admin)" : ""}`;
  })
  .catch(() => undefined)
  .finally(() => void render());
