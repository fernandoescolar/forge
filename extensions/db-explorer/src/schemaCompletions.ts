// What a query editor completes: SQL keywords, the tables and views of the connection's
// database, and their columns (described in the background, the first tables first). The
// lists are cached per connection and database for a few minutes.
import { useEffect, useState } from 'react';
import type { CompletionItem } from '@forge-ide/api';
import { sql } from './client';
import * as store from './store';

const KEYWORDS = [
  'SELECT', 'FROM', 'WHERE', 'AND', 'OR', 'NOT', 'NULL', 'IS', 'IN', 'LIKE', 'BETWEEN', 'EXISTS', 'AS', 'DISTINCT', 'ORDER BY', 'GROUP BY',
  'HAVING', 'LIMIT', 'OFFSET', 'JOIN', 'LEFT JOIN', 'RIGHT JOIN', 'INNER JOIN', 'FULL JOIN', 'CROSS JOIN', 'ON', 'UNION', 'UNION ALL',
  'INSERT INTO', 'VALUES', 'UPDATE', 'SET', 'DELETE FROM', 'CREATE TABLE', 'ALTER TABLE', 'DROP TABLE', 'CREATE INDEX', 'PRIMARY KEY',
  'FOREIGN KEY', 'REFERENCES', 'DEFAULT', 'CASE', 'WHEN', 'THEN', 'ELSE', 'END', 'COUNT', 'SUM', 'AVG', 'MIN', 'MAX', 'COALESCE',
  'CAST', 'WITH', 'RETURNING', 'ASC', 'DESC', 'TRUE', 'FALSE', 'BEGIN', 'COMMIT', 'ROLLBACK',
];

/** Tables whose columns are looked up, at most: a big schema keeps its table names. */
const MAX_DESCRIBED = 80;
const TTL = 5 * 60 * 1000;

type Cached = { at: number; items: CompletionItem[]; done: boolean };
const cache = new Map<string, Cached>();
const listeners = new Map<string, Set<(items: CompletionItem[]) => void>>();

const keywordItems: CompletionItem[] = KEYWORDS.map((k) => ({ label: k, kind: 'keyword' }));

function publish(key: string, items: CompletionItem[], done: boolean) {
  cache.set(key, { at: Date.now(), items, done });
  listeners.get(key)?.forEach((l) => l(items));
}

async function load(key: string, connectionId: string, database: string | null) {
  if (!(await store.ensureConnected(connectionId))) return;
  const objects = await sql.listObjects(connectionId, database, null).catch(() => []);
  const tables: CompletionItem[] = objects.map((o) => ({ label: o.name, kind: o.kind, detail: o.schema ? `${o.schema}.${o.name}` : undefined }));
  const schemas = [...new Set(objects.map((o) => o.schema).filter((s): s is string => !!s))].map((s) => ({ label: s, kind: 'schema' }));
  let items = [...tables, ...schemas, ...keywordItems];
  publish(key, items, false);
  const columns = new Map<string, CompletionItem>();
  for (const object of objects.slice(0, MAX_DESCRIBED)) {
    const described = await sql.describe({ connectionId, database, schema: object.schema, table: object.name }).catch(() => null);
    for (const c of described?.columns ?? []) {
      const existing = columns.get(c.name);
      // A column in several tables lists them.
      const detail = existing?.detail ? `${existing.detail}, ${object.name}` : `${object.name}.${c.name} ${c.type}`;
      columns.set(c.name, { label: c.name, kind: 'column', detail });
    }
  }
  items = [...tables, ...columns.values(), ...schemas, ...keywordItems];
  publish(key, items, true);
}

/** The completions of a query editor on `connectionId` (and `database`). */
export function useSchemaCompletions(connectionId: string, database: string | null): CompletionItem[] {
  const key = `${connectionId}:${database ?? ''}`;
  const [items, setItems] = useState<CompletionItem[]>(() => cache.get(key)?.items ?? keywordItems);
  useEffect(() => {
    const set = listeners.get(key) ?? new Set();
    listeners.set(key, set);
    set.add(setItems);
    const cached = cache.get(key);
    if (cached) setItems(cached.items);
    const engine = store.connection(connectionId)?.engine;
    const sqlEngine = engine && !store.isMongo(engine) && !store.isRedis(engine);
    if (sqlEngine && (!cached || (cached.done && Date.now() - cached.at > TTL))) {
      publish(key, cached?.items ?? keywordItems, false);
      load(key, connectionId, database).catch(() => {});
    }
    return () => {
      set.delete(setItems);
    };
  }, [key]);
  return items;
}

/** Forgets what was read of a connection's schema (after a change to it). */
export function invalidate(connectionId: string) {
  for (const key of [...cache.keys()]) if (key.startsWith(`${connectionId}:`)) cache.delete(key);
}
