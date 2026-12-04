import { test } from 'node:test';
import assert from 'node:assert/strict';
import { githubRepository, mergeEntry } from '../bin/registry-index.mjs';

test('reads GitHub repositories from package.json', () => {
  assert.equal(githubRepository('git+https://github.com/ana/db-ext.git'), 'ana/db-ext');
  assert.equal(githubRepository({ type: 'git', url: 'https://github.com/ana/db-ext' }), 'ana/db-ext');
  assert.equal(githubRepository('github:ana/db-ext'), 'ana/db-ext');
  assert.equal(githubRepository('ana/db-ext'), 'ana/db-ext');
  assert.equal(githubRepository('https://gitlab.com/ana/db-ext'), null);
  assert.equal(githubRepository(undefined), null);
});

test('adds a version to the index, keeping the others', () => {
  const v = (version) => ({ version, packages: [{ url: `u${version}`, sha256: 'x' }] });
  let index = { version: 1, extensions: [{ id: 'zeta', versions: [v('1.0.0')] }] };
  index = mergeEntry(index, { id: 'alpha', description: 'old', versions: [v('1.0.0')] });
  index = mergeEntry(index, { id: 'alpha', description: 'new', versions: [v('1.1.0')] });
  index = mergeEntry(index, { id: 'alpha', versions: [{ ...v('1.1.0'), engine: '^0.2.0' }] });
  assert.deepEqual(index.extensions.map((e) => e.id), ['alpha', 'zeta']);
  const alpha = index.extensions[0];
  assert.equal(alpha.description, 'new');
  assert.deepEqual(alpha.versions.map((x) => x.version), ['1.0.0', '1.1.0']);
  assert.equal(alpha.versions[1].engine, '^0.2.0', 'publishing a version again replaces it');
});

test('extensions in a folder of a bigger repository get tags of their own', async () => {
  const { releaseTag, repositoryDirectory } = await import('../bin/registry-index.mjs');
  assert.equal(releaseTag({ name: 'notes', version: '1.0.0', repository: 'https://github.com/ana/notes' }), 'v1.0.0');
  const inForge = { name: 'db-explorer', version: '0.2.0', repository: { url: 'https://github.com/o/forge', directory: './extensions/db-explorer/' } };
  assert.equal(repositoryDirectory(inForge), 'extensions/db-explorer');
  assert.equal(releaseTag(inForge), 'ext-db-explorer-v0.2.0');
});
