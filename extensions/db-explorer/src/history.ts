// The queries run in query tabs, newest first, per connection: kept in the extension's
// storage (the last 200 of each connection), to load or run one again.
import type { ExtensionContext } from '@forge-ide/api';

export type HistoryEntry = {
  sql: string;
  database: string | null;
  /** When it ran (ms since the epoch). */
  at: number;
  elapsedMs: number | null;
  /** Rows of its results, or null when it failed. */
  rows: number | null;
  error?: string;
};

const LIMIT = 200;
let ctx: ExtensionContext | null = null;
const cache = new Map<string, HistoryEntry[]>();

export function init(context: ExtensionContext) {
  ctx = context;
}

const key = (connectionId: string) => `history:${connectionId}`;

export async function entries(connectionId: string): Promise<HistoryEntry[]> {
  const cached = cache.get(connectionId);
  if (cached) return cached;
  const stored = (await ctx?.storage.get<HistoryEntry[]>(key(connectionId))) ?? [];
  cache.set(connectionId, stored);
  return stored;
}

/** Adds a query that ran; running the same text again moves it to the top. */
export async function record(connectionId: string, entry: HistoryEntry) {
  const list = (await entries(connectionId)).filter((e) => e.sql.trim() !== entry.sql.trim() || e.database !== entry.database);
  list.unshift(entry);
  list.length = Math.min(list.length, LIMIT);
  cache.set(connectionId, list);
  await ctx?.storage.set(key(connectionId), list);
}

export async function clear(connectionId: string) {
  cache.set(connectionId, []);
  await ctx?.storage.set(key(connectionId), []);
}

/** Forgets a deleted connection's history. */
export async function forget(connectionId: string) {
  cache.delete(connectionId);
  await ctx?.storage.set(key(connectionId), null);
}

/** `SELECT * FROM orders WHERE …` in one line, at most `max` characters. */
export function preview(sql: string, max = 90): string {
  const line = sql.replace(/\s+/g, ' ').trim();
  return line.length > max ? `${line.slice(0, max - 1)}…` : line;
}

/** `3 min ago`, `yesterday`, `12 Mar`. */
export function ago(at: number, now = Date.now()): string {
  const s = Math.max(0, Math.round((now - at) / 1000));
  if (s < 60) return 'just now';
  if (s < 3600) return `${Math.round(s / 60)} min ago`;
  if (s < 86400) return `${Math.round(s / 3600)} h ago`;
  if (s < 172800) return 'yesterday';
  return new Date(at).toLocaleDateString(undefined, { day: 'numeric', month: 'short' });
}
