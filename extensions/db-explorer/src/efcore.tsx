// Connections from a .NET project's configuration: the `ConnectionStrings` of its
// `appsettings*.json` files and of its user secrets (`secrets.json` of the project's
// `UserSecretsId`). The database comes from the Entity Framework Core provider the project
// references (SqlServer, Npgsql, MySql/Pomelo, Sqlite) or, failing that, from the
// connection string's own keys. Choosing one opens the connection form filled in: nothing
// is saved until it is.
import { useEffect, useState } from 'react';
import { forge, Button, Scroll, Spinner, Text, View } from '@forge-ide/api';
import type { Engine } from './client';
import * as store from './store';

export type Prefill = {
  name?: string;
  engine?: Engine;
  host?: string;
  port?: string;
  user?: string;
  password?: string;
  database?: string;
  file?: string;
  ssl?: 'disable' | 'prefer' | 'require';
  trustServerCertificate?: boolean;
};

export type Found = { name: string; source: string; connectionString: string; engine: Engine | null; prefill: Prefill };

/** JSON with line and block comments and trailing commas, as appsettings files allow. */
export function parseJsonc(text: string): unknown {
  let out = '';
  let inString = false;
  for (let i = 0; i < text.length; i++) {
    const c = text[i];
    if (inString) {
      out += c;
      if (c === '\\') out += text[++i] ?? '';
      else if (c === '"') inString = false;
      continue;
    }
    if (c === '"') {
      inString = true;
      out += c;
    } else if (c === '/' && text[i + 1] === '/') {
      while (i < text.length && text[i] !== '\n') i++;
      out += '\n';
    } else if (c === '/' && text[i + 1] === '*') {
      i += 2;
      while (i < text.length && !(text[i] === '*' && text[i + 1] === '/')) i++;
      i++;
    } else out += c;
  }
  return JSON.parse(out.replace(/,(\s*[}\]])/g, '$1').replace(/^﻿/, ''));
}

/** `Server=x;Database=y` → `{ server: 'x', database: 'y' }`, keys lower-cased, values unquoted. */
export function parseConnectionString(text: string): Record<string, string> {
  const result: Record<string, string> = {};
  let rest = text;
  while (rest.trim()) {
    const eq = rest.indexOf('=');
    if (eq < 0) break;
    const key = rest.slice(0, eq).trim().toLowerCase().replace(/\s+/g, ' ');
    rest = rest.slice(eq + 1).trimStart();
    let value: string;
    if (rest.startsWith('"') || rest.startsWith("'")) {
      const quote = rest[0];
      const end = rest.indexOf(quote, 1);
      value = end < 0 ? rest.slice(1) : rest.slice(1, end);
      rest = end < 0 ? '' : rest.slice(end + 1);
      rest = rest.slice(rest.indexOf(';') + 1 || rest.length);
    } else {
      const end = rest.indexOf(';');
      value = (end < 0 ? rest : rest.slice(0, end)).trim();
      rest = end < 0 ? '' : rest.slice(end + 1);
    }
    if (key) result[key] = value;
  }
  return result;
}

const first = (keys: Record<string, string>, ...names: string[]) => names.map((n) => keys[n]).find((v) => v !== undefined && v !== '');
const truthy = (v: string | undefined) => !!v && /^(true|yes|1|sspi)$/i.test(v.trim());

/** The engine of a project, from the EF Core provider package it references. */
export function providerEngine(projectText: string): Engine | null {
  if (/Microsoft\.EntityFrameworkCore\.SqlServer|Microsoft\.Data\.SqlClient|Aspire\.Microsoft\.EntityFrameworkCore\.SqlServer/i.test(projectText)) return 'mssql';
  if (/Npgsql/i.test(projectText)) return 'postgres';
  if (/Pomelo\.EntityFrameworkCore\.MySql|MySql\.EntityFrameworkCore|MySqlConnector/i.test(projectText)) return 'mysql';
  if (/Microsoft\.EntityFrameworkCore\.Sqlite|Microsoft\.Data\.Sqlite/i.test(projectText)) return 'sqlite';
  return null;
}

/** The engine a connection string's keys suggest, when the project doesn't say. */
export function guessEngine(keys: Record<string, string>): Engine | null {
  const source = first(keys, 'data source', 'datasource', 'filename');
  if (source && /\.(db|sqlite3?|db3)$/i.test(source) && !keys['initial catalog']) return 'sqlite';
  if ('initial catalog' in keys || 'trusted_connection' in keys || 'integrated security' in keys || 'trustservercertificate' in keys || 'multipleactiveresultsets' in keys) return 'mssql';
  if ('host' in keys || 'username' in keys) return 'postgres';
  if ('uid' in keys || 'sslmode' in keys || 'allowuservariables' in keys) return 'mysql';
  if ('server' in keys && ('user id' in keys || 'database' in keys)) return 'mssql';
  return null;
}

/** The connection form's fields for a connection string of `engine`; `dir` resolves SQLite files. */
export function prefillFor(name: string, connectionString: string, engine: Engine | null, dir: string): Prefill {
  const keys = parseConnectionString(connectionString);
  const kind = engine ?? guessEngine(keys) ?? 'mssql';
  if (kind === 'sqlite') {
    const file = first(keys, 'data source', 'datasource', 'filename') ?? '';
    const absolute = /^([a-zA-Z]:)?[\\/]/.test(file) ? file : `${dir}/${file}`;
    return { name, engine: 'sqlite', file: absolute };
  }
  let host = first(keys, 'server', 'host', 'data source', 'address', 'addr', 'network address') ?? 'localhost';
  let port = first(keys, 'port');
  if (kind === 'mssql') {
    // `tcp:host,1433`, `host\\INSTANCE`, `(localdb)\\MSSQLLocalDB`.
    host = host.replace(/^tcp:/i, '');
    const comma = host.lastIndexOf(',');
    if (comma >= 0) {
      port = host.slice(comma + 1).trim();
      host = host.slice(0, comma).trim();
    }
    if (host === '.' || /^\(local\)$/i.test(host)) host = 'localhost';
  }
  const ssl = first(keys, 'ssl mode', 'sslmode');
  return {
    name,
    engine: kind,
    host,
    port: port ?? '',
    user: first(keys, 'user id', 'userid', 'uid', 'user', 'username', 'user name') ?? '',
    password: first(keys, 'password', 'pwd') ?? '',
    database: first(keys, 'database', 'initial catalog', 'db') ?? '',
    ssl: ssl ? (/disable|none/i.test(ssl) ? 'disable' : /require|verify/i.test(ssl) ? 'require' : 'prefer') : undefined,
    trustServerCertificate: kind === 'mssql' ? truthy(first(keys, 'trustservercertificate', 'trust server certificate')) || undefined : undefined,
  };
}

/** The `ConnectionStrings` of a configuration file's JSON. */
export function connectionStrings(json: unknown): [string, string][] {
  const section = (json as Record<string, unknown> | null)?.['ConnectionStrings'];
  const flat = Object.entries((json as Record<string, unknown>) ?? {}).filter(([k, v]) => k.startsWith('ConnectionStrings:') && typeof v === 'string');
  const nested = section && typeof section === 'object' ? Object.entries(section as Record<string, unknown>).filter(([, v]) => typeof v === 'string') : [];
  return [...nested, ...flat.map(([k, v]) => [k.slice('ConnectionStrings:'.length), v])] as [string, string][];
}

const dirname = (path: string) => path.replace(/[\\/][^\\/]*$/, '');
const basename = (path: string) => path.split(/[\\/]/).pop() ?? path;

/** Where `dotnet user-secrets` keeps a project's secrets. */
async function userSecretsDir(): Promise<string | null> {
  try {
    if (forge.platform === 'win32') {
      const r = await forge.process.exec('cmd', { args: ['/c', 'echo %APPDATA%'], timeout: 5000 });
      return r.stdout.trim() ? `${r.stdout.trim()}\\Microsoft\\UserSecrets` : null;
    }
    const r = await forge.process.exec('sh', { args: ['-c', 'printf %s "$HOME"'], timeout: 5000 });
    return r.stdout.trim() ? `${r.stdout.trim()}/.microsoft/usersecrets` : null;
  } catch {
    return null;
  }
}

/** Every connection string the workspace's .NET projects configure. */
export async function findConnectionStrings(): Promise<Found[]> {
  const projects = await forge.workspace.findFiles('*.csproj');
  const projectTexts = new Map<string, string>();
  for (const p of projects) projectTexts.set(p, await forge.workspace.readFile(p).catch(() => ''));
  const engineIn = (dir: string) => {
    const project = projects.find((p) => dirname(p) === dir);
    return project ? providerEngine(projectTexts.get(project) ?? '') : null;
  };
  const found: Found[] = [];
  const add = (source: string, dir: string, json: unknown, projectEngine: Engine | null) => {
    for (const [name, cs] of connectionStrings(json)) {
      const engine = projectEngine ?? guessEngine(parseConnectionString(cs));
      found.push({ name, source, connectionString: cs, engine, prefill: prefillFor(name, cs, engine, dir) });
    }
  };
  for (const file of await forge.workspace.findFiles('appsettings*.json')) {
    if (/[\\/](bin|obj)[\\/]/.test(file)) continue;
    try {
      add(file, dirname(file), parseJsonc(await forge.workspace.readFile(file)), engineIn(dirname(file)));
    } catch {
      // Not JSON: skip it.
    }
  }
  const secrets = await userSecretsDir();
  if (secrets) {
    for (const [project, text] of projectTexts) {
      const id = /<UserSecretsId>\s*([^<\s]+)\s*<\/UserSecretsId>/.exec(text)?.[1];
      if (!id) continue;
      const file = `${secrets}/${id}/secrets.json`;
      try {
        add(`${basename(project)} · user secrets`, dirname(project), parseJsonc(await forge.workspace.readFile(file)), providerEngine(text));
      } catch {
        // No secrets set yet.
      }
    }
  }
  return found;
}

/** Hides the password of a connection string for display. */
export const redact = (cs: string) => cs.replace(/((?:password|pwd)\s*=\s*)("[^"]*"|'[^']*'|[^;]*)/gi, '$1••••');

export function EfConnectionsView({ onPick }: { onPick: (found: Found) => void }) {
  const [found, setFound] = useState<Found[] | { error: string } | null>(null);
  useEffect(() => {
    findConnectionStrings().then(setFound, (e) => setFound({ error: (e as Error).message }));
  }, []);
  if (!found) {
    return (
      <View style={{ grow: true, align: 'center', justify: 'center', gap: 8 }}>
        <Spinner />
        <Text style={{ color: 'muted' }}>Looking for connection strings…</Text>
      </View>
    );
  }
  if ('error' in found) return <Text style={{ color: 'error', padding: 12 }}>{found.error}</Text>;
  return (
    <Scroll style={{ grow: true }}>
      <View style={{ padding: 16, gap: 10, maxWidth: 820 }}>
        <Text style={{ size: 'lg', weight: 'bold' }}>Connection strings in this workspace</Text>
        <Text style={{ color: 'muted', size: 'sm' }}>From appsettings*.json and the projects' user secrets. Add one to open the connection form with it filled in.</Text>
        {found.length === 0 && <Text style={{ color: 'muted' }}>No ConnectionStrings found in appsettings*.json files or user secrets.</Text>}
        {found.map((f, i) => (
          <View key={i} style={{ direction: 'row', gap: 10, align: 'center', padding: 8, border: true, rounded: true }}>
            <View style={{ grow: true, gap: 2 }}>
              <Text style={{ weight: 'bold' }}>
                {f.name} <Text style={{ color: 'muted', size: 'sm' }}>{f.engine ? store.engineLabel(f.engine) : 'unknown database'}</Text>
              </Text>
              <Text style={{ size: 'sm', mono: true, color: 'muted' }}>{redact(f.connectionString)}</Text>
              <Text style={{ size: 'xs', color: 'muted' }}>{f.source}</Text>
            </View>
            <Button label="Add…" icon="plus" variant="filled" onClick={() => onPick(f)} />
          </View>
        ))}
      </View>
    </Scroll>
  );
}
