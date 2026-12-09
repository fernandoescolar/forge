// Helpers for the extension registry's index.json, shared by `forge-ext publish` and its tests.

/** `owner/name` of a GitHub repository URL (`git+https://github.com/o/n.git`, `github:o/n`, `o/n`). */
export function githubRepository(repository) {
  const url = typeof repository === 'string' ? repository : repository?.url;
  if (!url) return null;
  const m = /^(?:github:)?([\w.-]+)\/([\w.-]+?)(?:\.git)?$/.exec(url) ?? /github\.com[/:]([\w.-]+)\/([\w.-]+?)(?:\.git)?(?:[/#].*)?$/.exec(url);
  return m ? `${m[1]}/${m[2]}` : null;
}

/** `index` with `entry`'s version added (or replaced) and its details updated. */
export function mergeEntry(index, entry) {
  const extensions = [...(index.extensions ?? [])];
  const at = extensions.findIndex((e) => e.id === entry.id);
  const previous = at >= 0 ? extensions[at] : { versions: [] };
  const versions = [...previous.versions.filter((v) => !entry.versions.some((n) => n.version === v.version)), ...entry.versions];
  const merged = { ...entry, ...previous, ...entry, versions };
  if (at >= 0) extensions[at] = merged;
  else extensions.push(merged);
  extensions.sort((a, b) => a.id.localeCompare(b.id));
  return { ...index, version: index.version ?? 1, extensions };
}

/** The folder of a monorepo the extension lives in (`repository.directory`), or ''. */
export function repositoryDirectory(pkg) {
  const dir = typeof pkg.repository === 'object' ? pkg.repository?.directory : undefined;
  return dir ? dir.replace(/^\.?\/+/, '').replace(/\/+$/, '') : '';
}

/**
 * The release tag a version is published under: `v<version>` in the extension's own
 * repository; `ext-<name>-v<version>` when it lives in a folder of a bigger one (where `v…`
 * would be that repository's own versions, Forge's for instance).
 */
export function releaseTag(pkg) {
  return repositoryDirectory(pkg) ? `ext-${pkg.name.replace(/^@/, '').replace(/\//g, '-')}-v${pkg.version}` : `v${pkg.version}`;
}
