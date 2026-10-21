/**
 * The types the generated client (`./gen`) imports from `@weft/runtime`,
 * mapped here by `tsconfig.json`: Jacquard ships no Weft runtime, only
 * its own HTTP transport (`./transport.ts`). Same shapes as Weft's.
 */

/** A message envelope from the server. */
export interface OutgoingEnvelope {
  type: string;
  requestId?: string;
  payload: unknown;
}

/** A single call within a batch. */
export interface BatchCall {
  callId: number;
  msgType: string;
  payload: unknown;
}

/** Result of a single call in a batch. */
export interface BatchCallResult {
  callId: number;
  msgType: string;
  payload: unknown;
  ok: boolean;
}

/** All results of a batch, in call order. */
export interface BatchResponse {
  results: BatchCallResult[];
}

/** An open stream. */
export interface StreamHandle {
  cancel(): void;
}

/** What generated `*Client` classes talk through. */
export interface WeftTransport {
  request<Req, Res>(msgType: string, payload: Req): Promise<Res>;
  batchRequest(calls: BatchCall[]): Promise<BatchResponse>;
  openStream(msgType: string, payload: unknown, onFrame: (frame: OutgoingEnvelope) => void): StreamHandle;
  onPush(listener: (push: OutgoingEnvelope) => void): () => void;
}
