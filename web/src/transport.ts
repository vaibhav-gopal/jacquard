/**
 * The controller's HTTP transport for the generated client: each request
 * is `POST /<message path>` (Weft's default route) with a JSON body, and
 * pushes arrive over server-sent events (`GET /api/v1/events`).
 */

import type {
  BatchCall,
  BatchResponse,
  OutgoingEnvelope,
  StreamHandle,
  WeftTransport,
} from "@weft/runtime";
import { MSG } from "./gen/constants";

/** The event stream. */
export const EVENTS = "/api/v1/events";

/** A failed request: HTTP status and the controller's `error`. */
export class ApiError extends Error {
  constructor(
    readonly status: number,
    message: string,
  ) {
    super(message);
  }
}

/** Weft's default HTTP route of a message: dots become slashes. */
export function route(msgType: string): string {
  return "/" + msgType.replaceAll(".", "/");
}

type Source = Pick<EventSource, "addEventListener" | "close">;
type Fetch = (url: string, init: RequestInit) => Promise<Response>;

export class HttpTransport implements WeftTransport {
  private source: Source | undefined;
  private readonly listeners = new Set<(push: OutgoingEnvelope) => void>();

  constructor(
    private readonly base = "",
    private readonly fetchFn: Fetch = (url, init) => fetch(url, init),
    private readonly openEvents: (url: string) => Source = (url) => new EventSource(url),
  ) {}

  async request<Req, Res>(msgType: string, payload: Req): Promise<Res> {
    const resp = await this.fetchFn(this.base + route(msgType), {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(payload ?? {}),
    });
    const text = await resp.text();
    let body: unknown = null;
    try {
      body = text ? JSON.parse(text) : null;
    } catch {
      body = { error: text };
    }
    if (!resp.ok) {
      const error = (body as { error?: string } | null)?.error;
      throw new ApiError(resp.status, error ?? `HTTP ${resp.status}`);
    }
    return body as Res;
  }

  async batchRequest(calls: BatchCall[]): Promise<BatchResponse> {
    const results = await Promise.all(
      calls.map(async (c) => {
        try {
          const payload = await this.request(c.msgType, c.payload);
          return { callId: c.callId, msgType: `${c.msgType}.result`, payload, ok: true };
        } catch (e) {
          return { callId: c.callId, msgType: "error", payload: { message: String(e) }, ok: false };
        }
      }),
    );
    return { results };
  }

  openStream(): StreamHandle {
    throw new Error("the Jacquard API has no streams");
  }

  onPush(listener: (push: OutgoingEnvelope) => void): () => void {
    this.listeners.add(listener);
    if (!this.source) {
      this.source = this.openEvents(this.base + EVENTS);
      this.source.addEventListener(MSG.API_V1_EVENT, (e) => {
        const push = { type: MSG.API_V1_EVENT, payload: JSON.parse((e as MessageEvent).data) };
        for (const l of this.listeners) l(push);
      });
    }
    return () => {
      this.listeners.delete(listener);
      if (this.listeners.size === 0) {
        this.source?.close();
        this.source = undefined;
      }
    };
  }
}
