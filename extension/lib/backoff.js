// Reconnect delays: exponential with jitter, capped, reset after a good connection.

export class Backoff {
  constructor({ baseMs = 500, maxMs = 15000, random = Math.random } = {}) {
    this.baseMs = baseMs;
    this.maxMs = maxMs;
    this.random = random;
    this.attempt = 0;
  }

  /** Next wait in ms: base * 2^attempt (capped), scaled by a jitter factor in [0.5, 1]. */
  next() {
    const cap = Math.min(this.maxMs, this.baseMs * 2 ** Math.min(this.attempt, 16));
    this.attempt += 1;
    return Math.round(cap * (0.5 + this.random() * 0.5));
  }

  reset() {
    this.attempt = 0;
  }
}
