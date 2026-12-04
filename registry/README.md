# Forge extension registry

This repository is the catalogue Forge browses in **Extensions › Browse**. It contains a single file, [`index.json`](index.json), which lists each extension, its versions and where to download each version's packages. There is no server: Forge reads `index.json` from `raw.githubusercontent.com`, and the packages are files attached to GitHub releases of each extension's own repository.

> This folder in the Forge repository is the template for that repository (`fernandoescolar/forge-extensions`, or your own registry). Copy its contents to the root of a new repository.

## Publishing an extension

1. Give your extension's `package.json` a `version`, a GitHub `repository` and `engines.forge` (the extension API versions it works with, for example `"^0.2.0"`).
2. If it has sidecars, build them for every platform you support (`bin/<platform>/<name>`).
3. Run:

   ```bash
   npx forge-ext publish .
   ```

   This command:
   - packs the extension;
   - uploads the `.forgeext` file to the `v<version>` release of your repository, creating the release if it doesn't exist;
   - opens a pull request here adding the version to `index.json`.

   It needs the [GitHub CLI](https://cli.github.com) (`gh`), signed in. `--dry-run` only prints the entry, and `--index owner/repo` publishes to another registry.

Without `gh`, attach the package to a release yourself and open a pull request that adds an entry like this one. Use `forge-ext publish --dry-run` to print it with the right SHA-256 and size:

```json
{
  "id": "my-extension",
  "displayName": "My Extension",
  "description": "What it does",
  "author": "Ana",
  "repository": "https://github.com/ana/my-extension",
  "readme": "https://raw.githubusercontent.com/ana/my-extension/v1.0.0/README.md",
  "versions": [
    {
      "version": "1.0.0",
      "engine": "^0.2.0",
      "published": "2026-12-04",
      "packages": [
        {
          "platforms": ["darwin-arm64", "linux-x64"],
          "url": "https://github.com/ana/my-extension/releases/download/v1.0.0/my-extension-1.0.0.forgeext",
          "sha256": "…",
          "size": 123456
        }
      ]
    }
  ]
}
```

`platforms` lists the platforms the package's sidecars are built for. Leave it out for an extension without sidecars. A version can have several packages, for example one per platform.

## What every pull request is checked for

[`scripts/validate.mjs`](scripts/validate.mjs) runs on every pull request ([workflow](.github/workflows/validate.yml)):

- `index.json` follows the format ([schema](index.schema.json)). Ids are unique, versions are semver, and package URLs are release assets of the extension's repository.
- Each new package downloads, has the size and SHA-256 the index says, and contains the extension and version the index names, with the same `engines.forge`. Its sidecars must exist for every platform listed.
- Only the owner of an extension's repository, or a maintainer, can add or change its entry. The `MAINTAINERS` repository variable holds the maintainers' logins, comma-separated.
- Published versions are never removed or replaced: publish a new version instead.

Forge checks the SHA-256 of every download against `index.json` before installing it, and checks that the package contains the extension and version it expected. Reviewing pull requests here is what keeps the catalogue trustworthy.

## Using another registry

Set **Settings › Extensions › Registry** (`extensions.registry` in `extensions.json`) to the URL or path of another `index.json`. You can also build Forge with `FORGE_EXTENSIONS_INDEX=<url>` to change the default. `forge-ext publish --index owner/repo` (or `FORGE_EXTENSIONS_REPOSITORY`) publishes to it.
