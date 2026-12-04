// Saving a result set as CSV (RFC 4180: fields with commas, quotes or line breaks quoted,
// quotes doubled; NULL as an empty field) or JSON (an array of objects by column name).
import { forge } from '@forge-ide/api';
import type { Cell, ResultSet } from './client';

function csvField(value: Cell): string {
  if (value === null) return '';
  const text = String(value);
  return /[",\r\n]/.test(text) || text !== text.trim() ? `"${text.replace(/"/g, '""')}"` : text;
}

export function toCsv(result: Pick<ResultSet, 'columns' | 'rows'>, rows?: number[]): string {
  const picked = rows ? rows.map((r) => result.rows[r]).filter(Boolean) : result.rows;
  const lines = [result.columns.map((c) => csvField(c.name)).join(','), ...picked.map((row) => row.map(csvField).join(','))];
  return lines.join('\r\n') + '\r\n';
}

export function toJson(result: Pick<ResultSet, 'columns' | 'rows'>, rows?: number[]): string {
  const picked = rows ? rows.map((r) => result.rows[r]).filter(Boolean) : result.rows;
  // Columns with the same name (a join) get a suffix, so none is lost.
  const names: string[] = [];
  for (const c of result.columns) {
    let name = c.name || 'column';
    for (let n = 2; names.includes(name); n++) name = `${c.name}_${n}`;
    names.push(name);
  }
  const objects = picked.map((row) => Object.fromEntries(names.map((name, i) => [name, row[i] ?? null])));
  return JSON.stringify(objects, null, 2) + '\n';
}

/** Asks where to save `result` as `format` and writes it there. */
export async function exportResult(result: Pick<ResultSet, 'columns' | 'rows'>, format: 'csv' | 'json', name = 'result') {
  const path = await forge.window.saveFile({ name: `${name}.${format}` });
  if (!path) return;
  try {
    await forge.workspace.writeFile(path, format === 'csv' ? toCsv(result) : toJson(result));
    forge.window.showMessage(`Saved ${result.rows.length.toLocaleString()} rows to ${path}.`, 'info');
  } catch (e) {
    forge.window.showMessage(`Couldn't save the rows: ${(e as Error).message}`, 'error');
  }
}
