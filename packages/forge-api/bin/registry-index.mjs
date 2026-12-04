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
  const merged = { ...previous, ...entry, versions };
  if (at >= 0) extensions[at] = merged;
  else extensions.push(merged);
  extensions.sort((a, b) => a.id.localeCompare(b.id));
  return { ...index, version: index.version ?? 1, extensions };
}
