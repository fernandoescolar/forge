#!/usr/bin/env node
// forge-ext build [dir]           bundles a Forge extension (TS/TSX) into <dir>/dist/extension.js
// forge-ext watch [dir]           the same, again on every change
// forge-ext pack  [dir] [-o out]  builds it and packs it into a .forgeext file (a zip)
// forge-ext publish [dir] [--dry-run] [--index owner/repo]
//                                 packs it, uploads the package to a GitHub release of its
//                                 repository (`repository` in package.json) and opens a pull
//                                 request adding the version to the extension registry's
//                                 index.json; --dry-run only prints the index entry
//
// React and @forge-ide/api are provided by the host runtime, so they are mapped to its shared
// modules instead of being bundled: every extension renders through the same React.
//
// A package holds what the extension needs at run time: package.json, dist/, its pages and
// assets, its themes (`forge.themes`, `forge.iconThemes`) and its sidecars
// (bin/<platform>/<name>, declared in `forge.sidecars`). The rules
// match crates/forge-extension-host/src/package.rs, which installs and exports packages.
import { build, context } from 'esbuild';
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { existsSync, mkdtempSync, readdirSync, readFileSync, rmSync, statSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { basename, dirname, join, relative, resolve, sep } from 'node:path';
import { fileURLToPath } from 'node:url';
import { githubRepository, mergeEntry, releaseTag, repositoryDirectory } from './registry-index.mjs';
import { deflateRawSync } from 'node:zlib';

const argv = process.argv.slice(2);
const cmd = argv[0] ?? 'build';
const flag = (name) => (argv.indexOf(name) >= 0 ? argv[argv.indexOf(name) + 1] : null);
const out = flag('-o');
const withValue = new Set(['-o', '--index']);
const dir = argv.slice(1).find((a, i, all) => !a.startsWith('-') && !withValue.has(all[i])) ?? '.';
const dryRun = argv.includes('--dry-run');
if (!['build', 'watch', 'pack', 'publish'].includes(cmd)) {
  console.error('usage: forge-ext build|watch|pack|publish [extension-dir] [-o file.forgeext] [--dry-run] [--index owner/repo]');
  process.exit(1);
}
const root = resolve(dir);
// The extension API this forge-ext comes with: what `engines.forge` defaults to.
const apiVersion = JSON.parse(readFileSync(join(dirname(fileURLToPath(import.meta.url)), '..', 'package.json'), 'utf8')).version;
const pkg = JSON.parse(readFileSync(join(root, 'package.json'), 'utf8'));
const entry = join(root, pkg.forge?.entry ?? 'src/extension.tsx');
const themes = [...(pkg.forge?.themes ?? []), ...(pkg.forge?.iconThemes ?? [])];
// An extension that only brings themes has no code to build.
const codeless = !existsSync(entry) && themes.length > 0;

// `@forge/api`: the API's name before it was published as `@forge-ide/api`.
const shared = ['react', 'react/jsx-runtime', '@forge-ide/api', '@forge/api'];
const hostModules = {
  name: 'forge-host-modules',
  setup(b) {
    b.onResolve({ filter: new RegExp(`^(${shared.map((s) => s.replace('/', '\\/')).join('|')})$`) }, (args) => ({ path: args.path, namespace: 'forge-host' }));
    b.onLoad({ filter: /.*/, namespace: 'forge-host' }, (args) => ({
      contents: `module.exports = globalThis.__forge.modules[${JSON.stringify(args.path)}];`,
      loader: 'js',
    }));
  },
};

const options = {
  entryPoints: [entry],
  outfile: join(root, pkg.forge?.main ?? 'dist/extension.js'),
  bundle: true,
  format: 'iife',
  globalName: '__forgeExtension',
  platform: 'neutral',
  target: 'es2020',
  jsx: 'automatic',
  plugins: [hostModules],
  define: { 'process.env.NODE_ENV': '"production"' },
  logLevel: 'info',
};

// ------------------------------------------------------------------------------- packing

function pack() {
  const defaults = ['package.json', 'dist', 'assets', 'media', 'bin', 'themes', 'icon_themes', 'icons', 'README.md', 'CHANGELOG.md', 'LICENSE', 'LICENSE.md', 'icon.png'];
  const skipped = new Set(['node_modules', '.git', '.DS_Store']);
  const main = codeless ? null : (pkg.forge?.main ?? 'dist/extension.js');
  const roots = [...new Set([...(pkg.forge?.files ?? defaults), ...themes].map((f) => f.replace(/^\.\//, '').replace(/\/$/, '')).concat(['package.json', ...(main ? [main] : [])]))].sort();
  const sidecars = pkg.forge?.sidecars ?? [];

  const files = [];
  const walk = (path, name) => {
    const stat = statSync(path);
    if (stat.isDirectory()) {
      for (const child of readdirSync(path).sort()) if (!skipped.has(child)) walk(join(path, child), `${name}/${child}`);
    } else if (stat.isFile()) {
      const sidecar = name.startsWith('bin/') && sidecars.some((s) => name.endsWith(`/${s}`) || name.endsWith(`/${s}.exe`));
      files.push({ name, path, mode: sidecar ? 0o755 : stat.mode & 0o777 });
    }
  };
  for (const r of roots) {
    if (r.split('/').some((c) => c === '..' || c === '')) throw new Error(`\`${r}\` in forge.files must be a path inside the extension`);
    if (existsSync(join(root, r))) walk(join(root, r), r);
  }
  // Forge checks `engines.forge` (the extension API versions it works with) before
  // installing; an extension with code that doesn't say gets this API's minor versions.
  if (!codeless && !pkg.engines?.forge) {
    const range = `^${apiVersion}`;
    console.log(`  engines.forge: ${range} (not in package.json: add it to choose another range)`);
    const manifest = files.find((f) => f.name === 'package.json');
    manifest.data = Buffer.from(JSON.stringify({ ...pkg, engines: { ...pkg.engines, forge: range } }, null, 2) + '\n');
  }
  files.sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0));
  files.splice(0, files.length, ...files.filter((f, i) => i === 0 || f.name !== files[i - 1].name));

  for (const sidecar of sidecars) {
    const platforms = files.filter((f) => f.name.startsWith('bin/') && (f.name.endsWith(`/${sidecar}`) || f.name.endsWith(`/${sidecar}.exe`))).map((f) => f.name.split('/')[1]);
    if (platforms.length === 0) {
      console.error(`sidecar \`${sidecar}\` is not built: put it in bin/<platform>/${sidecar} (e.g. bin/darwin-arm64/${sidecar})`);
      process.exit(1);
    }
    console.log(`  ${sidecar}: ${platforms.join(', ')}`);
  }

  const name = pkg.name.replace(/^@/, '').replace(/\//g, '-');
  const target = resolve(out ?? join(root, `${name}${pkg.version ? `-${pkg.version}` : ''}.forgeext`));
  const data = zip(files);
  writeFileSync(target, data);
  console.log(`packed ${files.length} files into ${relative(process.cwd(), target) || target}`);
  // The platforms the package runs on: those every sidecar is built for.
  const platformsOf = (sidecar) => files.filter((f) => f.name.startsWith('bin/') && (f.name.endsWith(`/${sidecar}`) || f.name.endsWith(`/${sidecar}.exe`))).map((f) => f.name.split('/')[1]);
  const platforms = sidecars.length ? platformsOf(sidecars[0]).filter((p) => sidecars.every((s) => platformsOf(s).includes(p))).sort() : null;
  return { target, data, platforms };
}

// ------------------------------------------------------------------------------ publishing

/** The extension registry Forge reads by default (FORGE_EXTENSIONS_REPOSITORY for forks). */
const DEFAULT_INDEX_REPOSITORY = process.env.FORGE_EXTENSIONS_REPOSITORY ?? 'fernandoescolar/forge-extensions';

/** The registry's entry for this version of the extension. */
function indexEntry({ data, platforms, target }, repo) {
  const tag = releaseTag(pkg);
  const folder = repositoryDirectory(pkg);
  const raw = (file) => (repo && existsSync(join(root, file)) ? `https://raw.githubusercontent.com/${repo}/${tag}/${folder ? `${folder}/` : ''}${file}` : undefined);
  const author = typeof pkg.author === 'string' ? pkg.author.replace(/\s*[<(].*$/, '') : pkg.author?.name;
  const engine = pkg.engines?.forge ?? (codeless ? undefined : `^${apiVersion}`);
  const pkgEntry = { ...(platforms ? { platforms } : {}), url: `https://github.com/${repo ?? 'OWNER/REPO'}/releases/download/${tag}/${basename(target)}`, sha256: createHash('sha256').update(data).digest('hex'), size: data.length };
  return JSON.parse(JSON.stringify({
    id: pkg.name,
    displayName: pkg.displayName,
    description: pkg.description,
    author,
    repository: repo ? `https://github.com/${repo}` : undefined,
    icon: raw('icon.png'),
    readme: raw('README.md'),
    categories: pkg.forge?.categories ?? pkg.keywords,
    versions: [{ version: pkg.version, engine, published: new Date().toISOString().slice(0, 10), packages: [pkgEntry] }],
  }));
}

function sh(cmd, args, options = {}) {
  return execFileSync(cmd, args, { encoding: 'utf8', stdio: ['ignore', 'pipe', 'inherit'], ...options })?.trim() ?? '';
}

function publish(packed) {
  if (!pkg.version) fail('package.json has no version');
  const repo = githubRepository(pkg.repository);
  const entry = indexEntry(packed, repo);
  if (dryRun) {
    console.log(JSON.stringify(entry, null, 2));
    // On stderr, so the entry on stdout can still be piped.
    if (!repo) console.error('\nwarning: package.json has no GitHub `repository`, so this entry can\'t be published: its URL says OWNER/REPO and the registry requires `repository`. Add one, e.g. "repository": "https://github.com/<owner>/<name>".');
    return;
  }
  if (!repo) fail('package.json needs a GitHub `repository` to publish from: its releases hold the packages');
  try {
    sh('gh', ['--version']);
  } catch {
    fail(`publishing needs the GitHub CLI (gh). Without it: attach ${packed.target} to a release tagged ${releaseTag(pkg)} of ${repo}, then open a pull request on ${DEFAULT_INDEX_REPOSITORY} adding this to index.json:\n${JSON.stringify(entry, null, 2)}`);
  }
  const tag = releaseTag(pkg);
  // An extension in a folder of a bigger repository shares its releases: never mark its
  // release as the latest one, which is the repository's own (Forge's updater reads it).
  const shared = repositoryDirectory(pkg) ? ['--latest=false'] : [];
  let released = true;
  try {
    sh('gh', ['release', 'view', tag, '-R', repo]);
  } catch {
    released = false;
  }
  if (released) sh('gh', ['release', 'upload', tag, packed.target, '--clobber', '-R', repo], { stdio: 'inherit' });
  else sh('gh', ['release', 'create', tag, packed.target, '-R', repo, ...shared, '--title', `${pkg.displayName ?? pkg.name} ${pkg.version}`, '--notes', `${pkg.displayName ?? pkg.name} ${pkg.version} for Forge.`], { stdio: 'inherit' });
  console.log(`uploaded ${basename(packed.target)} to ${repo} ${tag}`);

  const index = flag('--index') ?? DEFAULT_INDEX_REPOSITORY;
  const login = sh('gh', ['api', 'user', '-q', '.login']);
  const [owner, name] = index.split('/');
  const work = mkdtempSync(join(tmpdir(), 'forge-ext-publish-'));
  try {
    let head = index;
    if (owner !== login) {
      sh('gh', ['repo', 'fork', index, '--clone=false'], { stdio: 'inherit' });
      sh('gh', ['repo', 'sync', `${login}/${name}`, '--source', index], { stdio: 'inherit' });
      head = `${login}/${name}`;
    }
    const checkout = join(work, name);
    sh('gh', ['repo', 'clone', head, checkout, '--', '--depth=1'], { stdio: 'inherit' });
    const branch = `publish/${pkg.name.replace(/[^\w.-]/g, '-')}-${pkg.version}`;
    sh('git', ['-C', checkout, 'checkout', '-b', branch]);
    const file = join(checkout, 'index.json');
    const current = existsSync(file) ? JSON.parse(readFileSync(file, 'utf8')) : { version: 1, extensions: [] };
    writeFileSync(file, JSON.stringify(mergeEntry(current, entry), null, 2) + '\n');
    sh('git', ['-C', checkout, 'commit', '-am', `${pkg.name} ${pkg.version}`]);
    sh('git', ['-C', checkout, 'push', '-u', 'origin', branch], { stdio: 'inherit' });
    const pr = sh('gh', ['pr', 'create', '-R', index, '--head', `${owner === login ? '' : `${login}:`}${branch}`, '--title', `${pkg.name} ${pkg.version}`, '--body', `Adds ${pkg.displayName ?? pkg.name} ${pkg.version} (${repo}).`]);
    console.log(`opened ${pr}`);
  } finally {
    rmSync(work, { recursive: true, force: true });
  }
}

function fail(message) {
  console.error(message);
  process.exit(1);
}

/** A zip archive of `files` (deflated, with unix permissions). */
function zip(files) {
  const locals = [];
  const centrals = [];
  let offset = 0;
  const { time, date } = dosTime(new Date());
  for (const f of files) {
    const data = f.data ?? readFileSync(f.path);
    const compressed = deflateRawSync(data, { level: 9 });
    const stored = compressed.length >= data.length;
    const body = stored ? data : compressed;
    const name = Buffer.from(f.name.split(sep).join('/'), 'utf8');
    const crc = crc32(data);

    const local = Buffer.alloc(30);
    local.writeUInt32LE(0x04034b50, 0);
    local.writeUInt16LE(20, 4); // version needed
    local.writeUInt16LE(0x0800, 6); // UTF-8 names
    local.writeUInt16LE(stored ? 0 : 8, 8);
    local.writeUInt16LE(time, 10);
    local.writeUInt16LE(date, 12);
    local.writeUInt32LE(crc, 14);
    local.writeUInt32LE(body.length, 18);
    local.writeUInt32LE(data.length, 22);
    local.writeUInt16LE(name.length, 26);
    local.writeUInt16LE(0, 28);
    locals.push(local, name, body);

    const central = Buffer.alloc(46);
    central.writeUInt32LE(0x02014b50, 0);
    central.writeUInt16LE((3 << 8) | 20, 4); // made by: unix
    central.writeUInt16LE(20, 6);
    central.writeUInt16LE(0x0800, 8);
    central.writeUInt16LE(stored ? 0 : 8, 10);
    central.writeUInt16LE(time, 12);
    central.writeUInt16LE(date, 14);
    central.writeUInt32LE(crc, 16);
    central.writeUInt32LE(body.length, 20);
    central.writeUInt32LE(data.length, 24);
    central.writeUInt16LE(name.length, 28);
    central.writeUInt32LE(((0o100000 | f.mode) << 16) >>> 0, 38); // regular file + permissions
    central.writeUInt32LE(offset, 42);
    centrals.push(central, name);

    offset += local.length + name.length + body.length;
  }
  const directory = Buffer.concat(centrals);
  const end = Buffer.alloc(22);
  end.writeUInt32LE(0x06054b50, 0);
  end.writeUInt16LE(files.length, 8);
  end.writeUInt16LE(files.length, 10);
  end.writeUInt32LE(directory.length, 12);
  end.writeUInt32LE(offset, 16);
  return Buffer.concat([...locals, directory, end]);
}

function dosTime(d) {
  return {
    time: (d.getHours() << 11) | (d.getMinutes() << 5) | Math.floor(d.getSeconds() / 2),
    date: ((d.getFullYear() - 1980) << 9) | ((d.getMonth() + 1) << 5) | d.getDate(),
  };
}

const CRC_TABLE = Array.from({ length: 256 }, (_, n) => {
  let c = n;
  for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
  return c >>> 0;
});

function crc32(buffer) {
  let c = 0xffffffff;
  for (const byte of buffer) c = CRC_TABLE[(c ^ byte) & 0xff] ^ (c >>> 8);
  return (c ^ 0xffffffff) >>> 0;
}

// Last, so the helpers above are initialised.
if (cmd === 'watch') {
  const ctx = await context(options);
  await ctx.watch();
} else {
  if (!codeless) await build(options);
  if (cmd === 'pack') pack();
  if (cmd === 'publish') publish(pack());
}
