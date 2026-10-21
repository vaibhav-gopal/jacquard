import { expect, test } from "bun:test";
import { DashboardClient } from "./gen/client";
import type { Audit } from "./gen/types";
import { ApiError, EVENTS, HttpTransport, route } from "./transport";
import { pendingCommand, shortPath } from "./view";

test("messages map to Weft's default routes", () => {
  expect(route("api.v1.actions.approve")).toBe("/api/v1/actions/approve");
});

test("requests POST JSON and surface the controller's errors", async () => {
  const calls: [string, RequestInit | undefined][] = [];
  const replies = [
    new Response(JSON.stringify({ login: "alice@example.com", machine: null, admin: true })),
    new Response(JSON.stringify({ error: "mallory may not call api.v1.actions.approve" }), { status: 403 }),
  ];
  const fetchFn = async (url: string, init: RequestInit) => {
    calls.push([url, init]);
    return replies.shift()!;
  };
  const api = new DashboardClient(new HttpTransport("http://c", fetchFn));

  expect((await api.whoami({})).admin).toBe(true);
  expect(calls[0]![0]).toBe("http://c/api/v1/whoami");
  expect(calls[0]![1]?.method).toBe("POST");

  const err = await api.approve({ release: "3", machines: ["mac"] }).catch((e) => e);
  expect(err).toBeInstanceOf(ApiError);
  expect((err as ApiError).status).toBe(403);
  expect(calls[1]![1]?.body).toBe(JSON.stringify({ release: "3", machines: ["mac"] }));
});

test("audit pushes come from the event stream", () => {
  const listeners: Record<string, (e: Event) => void> = {};
  let opened = "";
  let closed = false;
  const source = {
    addEventListener: (type: string, l: (e: Event) => void) => {
      listeners[type] = l;
    },
    close: () => {
      closed = true;
    },
  } as unknown as EventSource;
  const transport = new HttpTransport("", undefined, (url) => {
    opened = url;
    return source;
  });
  const api = new DashboardClient(transport);
  const got: Audit[] = [];
  const stop = api.onAudit((a) => got.push(a));
  expect(opened).toBe(EVENTS);
  const event = { id: "5", at: "1", kind: "report", actor: "box", target: "2", outcome: "ok", detail: "" };
  listeners["api.v1.event"]!(new MessageEvent("api.v1.event", { data: JSON.stringify({ event }) }));
  expect(got[0]!.event.id).toBe("5");
  stop();
  expect(closed).toBe(true);
});

test("view helpers", () => {
  expect(shortPath("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-hello-2.12")).toBe("01234567…-hello-2.12");
  expect(shortPath(null)).toBe("—");
  expect(pendingCommand({ kind: "action", target: "command:12", outcome: "pending" })).toBe("12");
  expect(pendingCommand({ kind: "action", target: "command:12", outcome: "ok" })).toBeUndefined();
});
