# Large blobs removed (slim checkout)

This change removes 330 binary evidence files totaling 151,684,753 bytes from
the working tree. The removed files are 206 `.gz`, 52 `.png`, 46 `.zip`, 6 `.bundle`, and
20 `.tar.gz` files, all under `docs/evidence/`. The directory decreases from
211,897,798 to 60,213,705 bytes.

READMEs, JSON records, manifests, archive indexes, hashes, and CI run IDs remain
available. Markdown links to binary files are replaced with inline code that
retains the path or URL and its visible label.

Every removed path, byte size, and SHA-256 is listed in `RECOVERY-INDEX.json`.
The base commit `cd24668f8fd6b270725149ad39a22b05c8842616` retains every removed
blob in Git history. To restore a file, export it outside the working tree and
verify its recorded digest.

```sh
git show cd24668f8fd6b270725149ad39a22b05c8842616:docs/evidence/example.zip > /tmp/example.zip
sha256sum /tmp/example.zip
```

Full clones remain large because the blobs remain in history. CI artifacts may
expire and are supplementary recovery sources. Historical bundle prerequisites
and restoration commands are documented in
`source-checkpoints-20261116/README.md`.

This change was automatically generated with AI assistance and reviewed before
merge.
