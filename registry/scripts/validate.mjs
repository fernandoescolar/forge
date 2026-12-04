#!/usr/bin/env node
// Checks the extension registry's index.json:
//
//   node scripts/validate.mjs index.json                  its structure only
//   node scripts/validate.mjs index.json --base old.json  and each package new since old.json
//   node scripts/validate.mjs index.json --all            and every package
//
// A package is checked by downloading it: its size and SHA-256 must be the index's, and the
// package.json inside must be the extension and version the index says, with the same
// engines.forge, and with its sidecars built for every platform the index lists.
//
// With --base, an extension already in the index may only be changed by the owner of its
// repository or by a maintainer (PR_AUTHOR, MAINTAINERS: comma-separated logins), and its
// repository can't change. Published versions can't be removed or replaced: publish a new one.
import { readFileSync } from 'node:fs';
import { createHash } from 'node:crypto';
import { inflateRawSync } from 'node:zlib';

const argv = process.argv.slice(2);
const file = argv.find((a, i) => !a.startsWith('--') && argv[i - 1] !== '--base') ?? 'index.json';
const baseFile = argv.includes('--base') ? argv[argv.indexOf('--base') + 1] : null;
const all = argv.includes('--all');

const errors = [];
const fail = (where, message) => errors.push(`${where}: ${message}`);

const SEMVER = /^\d+\.\d+\.\d+(-[0-9A-Za-z.-]+)?(\+[0-9A-Za-z.-]+)?$/;
const RANGE = /^[\s\d.xX*^~<>=|-]+$/;
const ID = /^[a-z0-9][a-z0-9._-]*$/;
const PLATFORM = /^(darwin|linux|win32)-(arm64|x64)$/;

function checkStructure(index) {
  if (index.version !== 1) fail('index', 'version must be 1');
  if (!Array.isArray(index.extensions)) return fail('index', 'extensions must be an array');
  const ids = new Set();
  for (const [i, e] of index.extensions.entries()) {
    const where = `extensions[${i}] (${e?.id ?? '?'})`;
    if (typeof e?.id !== 'string' || !ID.test(e.id)) fail(where, 'id must be a lower-case package name');
    if (ids.has(e.id)) fail(where, 'id is listed twice');
    ids.add(e.id);
    if (typeof e.repository !== 'string' || !/^https:\/\/github\.com\/[\w.-]+\/[\w.-]+$/.test(e.repository)) fail(where, 'repository must be https://github.com/<owner>/<name>');
    for (const key of ['displayName', 'description', 'author', 'icon', 'readme']) if (e[key] !== undefined && typeof e[key] !== 'string') fail(where, `${key} must be a string`);
    if (!Array.isArray(e.versions) || e.versions.length === 0) {
      fail(where, 'versions must list at least one version');
      continue;
    }
    const versions = new Set();
    for (const v of e.versions) {
      const at = `${where} ${v?.version ?? '?'}`;
      if (typeof v?.version !== 'string' || !SEMVER.test(v.version)) fail(at, 'version must be semver');
      if (versions.has(v.version)) fail(at, 'version is listed twice');
      versions.add(v.version);
      if (v.engine !== undefined && (typeof v.engine !== 'string' || !RANGE.test(v.engine))) fail(at, 'engine must be a semver range');
      if (!Array.isArray(v.packages) || v.packages.length === 0) {
        fail(at, 'packages must list at least one package');
        continue;
      }
      for (const p of v.packages) {
        if (typeof p?.url !== 'string' || !p.url.startsWith(`${e.repository}/releases/download/`)) fail(at, `package url must be a release asset of ${e.repository}`);
        if (typeof p?.sha256 !== 'string' || !/^[0-9a-f]{64}$/.test(p.sha256)) fail(at, 'sha256 must be 64 lower-case hex digits');
        if (p.size !== undefined && !(Number.isInteger(p.size) && p.size > 0)) fail(at, 'size must be a positive integer');
        if (p.platforms !== undefined && (!Array.isArray(p.platforms) || p.platforms.length === 0 || !p.platforms.every((x) => PLATFORM.test(x)))) fail(at, 'platforms must be names like linux-x64 or darwin-arm64');
      }
    }
  }
}

const repoOwner = (repository) => /^https:\/\/github\.com\/([\w.-]+)\//.exec(repository ?? '')?.[1]?.toLowerCase();

/** What changed since `base`: changed extensions are checked for ownership; new packages are returned. */
function compare(index, base) {
  const author = (process.env.PR_AUTHOR ?? '').toLowerCase();
  const maintainers = (process.env.MAINTAINERS ?? '').split(',').map((s) => s.trim().toLowerCase()).filter(Boolean);
  const fresh = [];
  for (const e of index.extensions) {
    const old = base.extensions?.find((b) => b.id === e.id);
    if (old && JSON.stringify(old) !== JSON.stringify(e)) {
      if (author && !maintainers.includes(author) && repoOwner(old.repository) !== author) fail(e.id, `only ${repoOwner(old.repository)} (the repository's owner) or a maintainer can change this extension`);
      if (old.repository !== e.repository && !maintainers.includes(author)) fail(e.id, 'the repository of a published extension can only be changed by a maintainer');
      for (const v of old.versions) {
        const now = e.versions.find((n) => n.version === v.version);
        if (!now) fail(e.id, `version ${v.version} was removed: published versions stay`);
        else if (JSON.stringify(now.packages) !== JSON.stringify(v.packages)) fail(e.id, `version ${v.version} changed its packages: publish a new version instead`);
      }
    }
    if (!old && author && !maintainers.includes(author) && repoOwner(e.repository) !== author) fail(e.id, `a new extension must be submitted by its repository's owner (${repoOwner(e.repository)}) or a maintainer`);
    for (const v of e.versions) {
      const oldVersion = old?.versions.find((o) => o.version === v.version);
      for (const p of v.packages) if (!oldVersion?.packages.some((o) => o.url === p.url && o.sha256 === p.sha256)) fresh.push({ entry: e, version: v, package: p });
    }
  }
  for (const b of base.extensions ?? []) if (!index.extensions.some((e) => e.id === b.id) && !maintainers.includes(author)) fail(b.id, 'only a maintainer can remove an extension');
  return fresh;
}

/** The files of a zip archive, by name. */
export function unzip(data) {
  const files = new Map();
  let end = data.length - 22;
  while (end >= 0 && data.readUInt32LE(end) !== 0x06054b50) end--;
  if (end < 0) throw new Error('not a zip file');
  const count = data.readUInt16LE(end + 10);
  let at = data.readUInt32LE(end + 16);
  for (let i = 0; i < count; i++) {
    if (data.readUInt32LE(at) !== 0x02014b50) throw new Error('bad zip directory');
    const method = data.readUInt16LE(at + 10);
    const compressed = data.readUInt32LE(at + 20);
    const nameLength = data.readUInt16LE(at + 28);
    const extra = data.readUInt16LE(at + 30);
    const comment = data.readUInt16LE(at + 32);
    const local = data.readUInt32LE(at + 42);
    const name = data.subarray(at + 46, at + 46 + nameLength).toString('utf8');
    const start = local + 30 + data.readUInt16LE(local + 26) + data.readUInt16LE(local + 28);
    const body = data.subarray(start, start + compressed);
    if (!name.endsWith('/')) files.set(name, method === 0 ? body : method === 8 ? inflateRawSync(body) : null);
    at += 46 + nameLength + extra + comment;
  }
  return files;
}

async function checkPackage({ entry, version, package: p }) {
  const where = `${entry.id} ${version.version} (${p.url})`;
  let data;
  try {
    const response = await fetch(p.url, { redirect: 'follow' });
    if (!response.ok) return fail(where, `download answered ${response.status}`);
    data = Buffer.from(await response.arrayBuffer());
  } catch (e) {
    return fail(where, `cannot download it: ${e.message}`);
  }
  if (p.size !== undefined && data.length !== p.size) fail(where, `it has ${data.length} bytes, and the index says ${p.size}`);
  const sha = createHash('sha256').update(data).digest('hex');
  if (sha !== p.sha256) fail(where, `its SHA-256 is ${sha}, and the index says ${p.sha256}`);
  let files;
  try {
    files = unzip(data);
  } catch (e) {
    return fail(where, `not an extension package: ${e.message}`);
  }
  // Packages hold the extension at the root, or in one folder.
  const manifestName = [...files.keys()].find((n) => n === 'package.json' || /^[^/]+\/package\.json$/.test(n));
  if (!manifestName || !files.get(manifestName)) return fail(where, 'it has no package.json');
  const prefix = manifestName.slice(0, -'package.json'.length);
  const manifest = JSON.parse(files.get(manifestName).toString('utf8'));
  if (manifest.name !== entry.id) fail(where, `its package.json is \`${manifest.name}\`, not \`${entry.id}\``);
  if (manifest.version !== version.version) fail(where, `its package.json is version ${manifest.version}, not ${version.version}`);
  if ((manifest.engines?.forge ?? undefined) !== (version.engine ?? undefined)) fail(where, `its engines.forge is ${manifest.engines?.forge ?? '(none)'}, and the index says ${version.engine ?? '(none)'}`);
  if (!manifest.forge) fail(where, 'its package.json has no `forge` section');
  const sidecars = manifest.forge?.sidecars ?? [];
  if (sidecars.length && !p.platforms) fail(where, 'it has sidecars, so the index must list its platforms');
  if (!sidecars.length && p.platforms) fail(where, 'it has no sidecars, so the index must not list platforms');
  for (const platform of p.platforms ?? []) {
    for (const sidecar of sidecars) {
      if (!files.has(`${prefix}bin/${platform}/${sidecar}`) && !files.has(`${prefix}bin/${platform}/${sidecar}.exe`)) fail(where, `sidecar ${sidecar} is not built for ${platform}`);
    }
  }
}

const index = JSON.parse(readFileSync(file, 'utf8'));
checkStructure(index);
let packages = [];
if (errors.length === 0) {
  if (baseFile) packages = compare(index, JSON.parse(readFileSync(baseFile, 'utf8')));
  else if (all) packages = index.extensions.flatMap((entry) => entry.versions.flatMap((version) => version.packages.map((p) => ({ entry, version, package: p }))));
  for (const p of packages) await checkPackage(p);
}
if (errors.length) {
  console.error(errors.map((e) => `✗ ${e}`).join('\n'));
  process.exit(1);
}
console.log(`✓ ${index.extensions.length} extensions; ${packages.length} packages checked`);
