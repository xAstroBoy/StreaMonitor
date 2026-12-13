# Releasing

1. Bump `version` in `[workspace.package]` of `Cargo.toml`.
2. Commit, then tag and push:

   ```sh
   git tag v3.0.1
   git push origin main v3.0.1
   ```

3. The *Build & Release* workflow builds the Windows zip (all five tools) and
   the Linux headless binary, attaches both to the GitHub release, and pushes
   the Docker image to `ghcr.io/<owner>/streamonitor`.

Before tagging, run the live site probes locally (CI does not reach the sites):

```sh
cargo run -p sm-sites --example probe -- --all
```
