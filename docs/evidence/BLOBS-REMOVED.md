# Large blobs removed (slim checkout)

Binary evidence blobs (`*.zip`, `*.tar.gz`, `*.log.gz`, `*.png/jpg`, `*.bundle`, ~142M across 324 files) were removed from this branch to slim checkout from ~212M to a few MB.

- Source records (READMEs, `*.json`, manifests, `archive-index.json`, hashes, CI run IDs) are kept untouched, so every claim stays pinned and re-fetchable from CI artifacts.
- To reproduce: fetch the original artifact via the pinned CI run / `download_url` / `archive-index.json` entry and verify sha256.
- This PR was requested by the maintainer in group chat ("true blow-up, you decide"). Review the removed-file list carefully before merge.
