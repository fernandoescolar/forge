// The entity-relationship diagram of a database (or one of its schemas): its tables with
// their columns, primary keys (🔑) and foreign keys (→), and a line from each foreign key
// to the table it refers to. Drawn as an SVG, tables laid out in layers: those nothing
// refers to on the left, the tables they point to further right.
import { useEffect, useState } from 'react';
import { forge, Button, Image, Scroll, Spinner, Text, View } from '@forge-ide/api';
import { sql } from './client';
import type { ColumnDetail, ForeignKey } from './client';
import * as store from './store';

export type DiagramTable = { name: string; columns: ColumnDetail[] };

const W = 240;
const ROW = 20;
const HEAD = 28;
const GAP_X = 90;
const GAP_Y = 28;
const MAX_COLUMNS = 24;
const MAX_TABLES = 120;

const escape = (s: string) => s.replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;').replace(/"/g, '&quot;');
const clip = (s: string, n: number) => (s.length > n ? `${s.slice(0, n - 1)}…` : s);

/** Each table's layer: how far along the references it is (tables nothing refers to first). */
export function layers(tables: DiagramTable[], keys: ForeignKey[]): Map<string, number> {
  const names = new Set(tables.map((t) => t.name));
  const refs = new Map<string, Set<string>>();
  for (const k of keys) {
    if (!names.has(k.table) || !names.has(k.refTable) || k.table === k.refTable) continue;
    if (!refs.has(k.table)) refs.set(k.table, new Set());
    refs.get(k.table)!.add(k.refTable);
  }
  const layer = new Map<string, number>();
  // Longest path from a table to those it refers to, cycles cut by the depth limit.
  const depth = (name: string, seen: Set<string>): number => {
    if (layer.has(name)) return layer.get(name)!;
    if (seen.has(name)) return 0;
    seen.add(name);
    let d = 0;
    for (const r of refs.get(name) ?? []) d = Math.max(d, depth(r, seen) + 1);
    seen.delete(name);
    layer.set(name, d);
    return d;
  };
  for (const t of tables) depth(t.name, new Set());
  // Referenced tables go right: flip so the most referring ones are at 0.
  const max = Math.max(0, ...layer.values());
  for (const [name, d] of layer) layer.set(name, max - d);
  return layer;
}

/** The diagram as an SVG document, and its size. */
export function svg(tables: DiagramTable[], keys: ForeignKey[], dark: boolean): { svg: string; width: number; height: number } {
  const colors = dark
    ? { bg: '#1e1e1e', box: '#252526', head: '#2d3a4f', border: '#3c3c3c', text: '#d4d4d4', muted: '#8a8a8a', key: '#d7ba7d', fk: '#4fc1ff', line: '#5a8fd0' }
    : { bg: '#ffffff', box: '#fbfbfb', head: '#e3ecfa', border: '#c8c8c8', text: '#1f1f1f', muted: '#6e6e6e', key: '#9a6700', fk: '#0969da', line: '#4a7fc8' };
  const layer = layers(tables, keys);
  const columnsOf = (t: DiagramTable) => Math.min(t.columns.length, MAX_COLUMNS) + (t.columns.length > MAX_COLUMNS ? 1 : 0);
  const height = (t: DiagramTable) => HEAD + columnsOf(t) * ROW + 8;
  const fkColumns = new Set(keys.map((k) => `${k.table}.${k.column}`));
  const byLayer = new Map<number, DiagramTable[]>();
  for (const t of tables) {
    const l = layer.get(t.name) ?? 0;
    if (!byLayer.has(l)) byLayer.set(l, []);
    byLayer.get(l)!.push(t);
  }
  const position = new Map<string, { x: number; y: number; h: number }>();
  let width = 0;
  let total = 0;
  for (const [l, group] of [...byLayer.entries()].sort((a, b) => a[0] - b[0])) {
    let y = 20;
    const x = 20 + l * (W + GAP_X);
    for (const t of group.sort((a, b) => a.name.localeCompare(b.name))) {
      const h = height(t);
      position.set(t.name, { x, y, h });
      y += h + GAP_Y;
    }
    width = Math.max(width, x + W + 20);
    total = Math.max(total, y);
  }
  const rowY = (table: string, column: string) => {
    const t = tables.find((x) => x.name === table);
    const p = position.get(table);
    if (!t || !p) return null;
    const i = Math.max(0, Math.min(t.columns.findIndex((c) => c.name === column), MAX_COLUMNS - 1));
    return p.y + HEAD + i * ROW + ROW / 2 + 2;
  };
  const parts: string[] = [];
  parts.push(`<rect width="100%" height="100%" fill="${colors.bg}"/>`);
  for (const k of keys) {
    const from = position.get(k.table);
    const to = position.get(k.refTable);
    const y1 = rowY(k.table, k.column);
    const y2 = rowY(k.refTable, k.refColumn);
    if (!from || !to || y1 === null || y2 === null) continue;
    let x1: number, x2: number, path: string;
    if (k.table === k.refTable) {
      x1 = from.x + W;
      path = `M ${x1} ${y1} C ${x1 + 40} ${y1}, ${x1 + 40} ${y2}, ${x1} ${y2}`;
    } else {
      const rightward = to.x >= from.x;
      x1 = rightward ? from.x + W : from.x;
      x2 = rightward ? to.x : to.x + W;
      const bend = Math.max(30, Math.abs(x2 - x1) / 2);
      const c1 = rightward ? x1 + bend : x1 - bend;
      const c2 = rightward ? x2 - bend : x2 + bend;
      path = `M ${x1} ${y1} C ${c1} ${y1}, ${c2} ${y2}, ${x2} ${y2}`;
    }
    parts.push(`<path d="${path}" fill="none" stroke="${colors.line}" stroke-width="1.4" marker-end="url(#arrow)"/>`);
  }
  for (const t of tables) {
    const p = position.get(t.name)!;
    parts.push(`<rect x="${p.x}" y="${p.y}" width="${W}" height="${p.h}" rx="6" fill="${colors.box}" stroke="${colors.border}"/>`);
    parts.push(`<path d="M ${p.x} ${p.y + 6} a 6 6 0 0 1 6 -6 h ${W - 12} a 6 6 0 0 1 6 6 v ${HEAD - 6} h ${-W} z" fill="${colors.head}"/>`);
    parts.push(`<text x="${p.x + 10}" y="${p.y + 19}" font-weight="600" fill="${colors.text}">${escape(clip(t.name, 30))}</text>`);
    t.columns.slice(0, MAX_COLUMNS).forEach((c, i) => {
      const y = p.y + HEAD + i * ROW + 15;
      const fk = fkColumns.has(`${t.name}.${c.name}`);
      const mark = c.primaryKey ? '🔑 ' : fk ? '→ ' : '';
      const color = c.primaryKey ? colors.key : fk ? colors.fk : colors.text;
      parts.push(`<text x="${p.x + 10}" y="${y}" fill="${color}">${escape(mark + clip(c.name, 22))}</text>`);
      parts.push(`<text x="${p.x + W - 10}" y="${y}" text-anchor="end" fill="${colors.muted}">${escape(clip(c.type.toLowerCase(), 14))}${c.nullable ? '?' : ''}</text>`);
    });
    if (t.columns.length > MAX_COLUMNS) {
      parts.push(`<text x="${p.x + 10}" y="${p.y + HEAD + MAX_COLUMNS * ROW + 15}" fill="${colors.muted}">… ${t.columns.length - MAX_COLUMNS} more</text>`);
    }
  }
  const height2 = Math.max(total, 60);
  const doc =
    `<svg xmlns="http://www.w3.org/2000/svg" width="${width}" height="${height2}" viewBox="0 0 ${width} ${height2}" font-family="-apple-system, Segoe UI, Ubuntu, sans-serif" font-size="12">` +
    `<defs><marker id="arrow" viewBox="0 0 10 10" refX="10" refY="5" markerWidth="7" markerHeight="7" orient="auto-start-reverse"><path d="M 0 0 L 10 5 L 0 10 z" fill="${colors.line}"/></marker></defs>` +
    parts.join('') +
    `</svg>`;
  return { svg: doc, width, height: height2 };
}

/** The UTF-8 bytes of `text` (the extension runtime has no `TextEncoder`). */
function utf8(text: string): number[] {
  const bytes: number[] = [];
  for (const ch of text) {
    const c = ch.codePointAt(0)!;
    if (c < 0x80) bytes.push(c);
    else if (c < 0x800) bytes.push(0xc0 | (c >> 6), 0x80 | (c & 63));
    else if (c < 0x10000) bytes.push(0xe0 | (c >> 12), 0x80 | ((c >> 6) & 63), 0x80 | (c & 63));
    else bytes.push(0xf0 | (c >> 18), 0x80 | ((c >> 12) & 63), 0x80 | ((c >> 6) & 63), 0x80 | (c & 63));
  }
  return bytes;
}

/** base64 of UTF-8 text, without `btoa`'s Latin-1 limit. */
export function base64(text: string): string {
  const bytes = utf8(text);
  const alphabet = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/';
  let out = '';
  for (let i = 0; i < bytes.length; i += 3) {
    const [a, b, c] = [bytes[i], bytes[i + 1], bytes[i + 2]];
    const n = (a << 16) | ((b ?? 0) << 8) | (c ?? 0);
    out += alphabet[(n >> 18) & 63] + alphabet[(n >> 12) & 63] + (b === undefined ? '=' : alphabet[(n >> 6) & 63]) + (c === undefined ? '=' : alphabet[n & 63]);
  }
  return out;
}

type Loaded = { tables: DiagramTable[]; keys: ForeignKey[]; skipped: number } | { error: string };

export function DiagramView({ connectionId, database, schema }: { connectionId: string; database: string | null; schema: string | null }) {
  const [loaded, setLoaded] = useState<Loaded | null>(null);
  const [version, setVersion] = useState(0);
  // Extensions don't know the theme's appearance: the diagram's own background is a choice.
  const [dark, setDark] = useState(true);

  useEffect(() => {
    setLoaded(null);
    (async () => {
      if (!(await store.ensureConnected(connectionId))) throw new Error('Not connected.');
      const objects = (await sql.listObjects(connectionId, database, schema)).filter((o) => o.kind === 'table');
      const picked = objects.slice(0, MAX_TABLES);
      const tables: DiagramTable[] = [];
      for (const o of picked) {
        const d = await sql.describe({ connectionId, database, schema: o.schema ?? schema, table: o.name }).catch(() => null);
        if (d) tables.push({ name: o.name, columns: d.columns });
      }
      const keys = await sql.foreignKeys(connectionId, database, schema ?? picked[0]?.schema ?? null);
      setLoaded({ tables, keys, skipped: objects.length - picked.length });
    })().catch((e) => setLoaded({ error: (e as Error).message }));
  }, [connectionId, database, schema, version]);

  if (!loaded) {
    return (
      <View style={{ grow: true, align: 'center', justify: 'center', gap: 8 }}>
        <Spinner />
        <Text style={{ color: 'muted' }}>Reading the tables and their keys…</Text>
      </View>
    );
  }
  if ('error' in loaded) return <Text style={{ color: 'error', padding: 12 }}>{loaded.error}</Text>;
  const { svg: doc, width, height } = svg(loaded.tables, loaded.keys, dark);
  const save = async () => {
    const path = await forge.window.saveFile({ name: `${schema ?? database ?? 'diagram'}.svg` });
    if (path) await forge.workspace.writeFile(path, doc);
  };
  return (
    <View style={{ grow: true }}>
      <View style={{ direction: 'row', gap: 8, paddingX: 8, paddingY: 4, borderSide: 'bottom', align: 'center' }}>
        <Text style={{ size: 'sm', color: 'muted' }}>
          {loaded.tables.length} tables · {new Set(loaded.keys.map((k) => `${k.table}:${k.name}`)).size} foreign keys{loaded.skipped > 0 ? ` · ${loaded.skipped} more tables not shown` : ''}
        </Text>
        <View style={{ grow: true }} />
        <Button label={dark ? 'Light Background' : 'Dark Background'} icon="eye" onClick={() => setDark((d) => !d)} />
        <Button label="Refresh" icon="rotate_cw" onClick={() => setVersion((v) => v + 1)} />
        <Button label="Save as SVG…" icon="download" onClick={save} />
      </View>
      <Scroll style={{ grow: true }}>
        {loaded.tables.length === 0 ? (
          <Text style={{ color: 'muted', padding: 12 }}>No tables here.</Text>
        ) : (
          <Image src={`data:image/svg+xml;base64,${base64(doc)}`} alt="Entity-relationship diagram" fit="none" style={{ width, height }} />
        )}
      </Scroll>
    </View>
  );
}
