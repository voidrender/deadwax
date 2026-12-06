# Packaging

These files are templates for the Homebrew tap and the AUR package. Both build from the source tarball of a tagged GitHub release. The release workflow (`.github/workflows/release.yml`) fills in the version and checksum and publishes both. It also publishes the crate to crates.io.

## Releasing a version

1. Set `version` in `Cargo.toml`, run `cargo check` so `Cargo.lock` picks it up, and commit to `main`.
2. Tag the commit and push the tag:

   ```sh
   git tag v0.2.0
   git push origin v0.2.0
   ```

The tag starts the release workflow, which:

1. Stops if the tag doesn't match the version in `Cargo.toml`.
2. Runs CI on the tagged commit.
3. Creates the GitHub release with generated notes.
4. Publishes the crate to crates.io through trusted publishing, unless that version is already there.
5. Installs, tests and audits the formula on macOS and Linux from a local tap, then commits it to your tap.
6. Builds the AUR package in an Arch Linux container, running its tests, attaches the `PKGBUILD` to the release, then pushes `PKGBUILD` and `.SRCINFO` to the AUR.

Rerunning a failed job is safe. An existing release is kept, a version already on crates.io is skipped, and a formula or PKGBUILD that hasn't changed isn't committed again.

## Dry run

The release dry run (`.github/workflows/release-dry-run.yml`) does what a release does to the crate, the formula and the AUR package, but publishes nothing. It runs `cargo publish --dry-run`, which builds the crate from the packaged files alone. It also builds a tarball of the current commit the way GitHub does, then installs, tests and audits the formula on macOS and Linux and builds the AUR package with its `check()` on Arch Linux. It runs on pull requests that change the packaging, the release scripts, the notifier, or `Cargo.toml`, and you can start it on any branch from the Actions tab.

The dry run downloads dependencies from crates.io but never publishes to crates.io, the tap or the AUR, so it doesn't check trusted publishing or the secrets. The commands below check the tap token and the AUR key before tagging. They don't check trusted publishing. For that, confirm the publisher is listed under Settings → Trusted Publishing on the crate's crates.io page.

```sh
# The tap token: lists the tap's branches, or fails if the token can't read it.
git ls-remote "https://x-access-token:$TOKEN@github.com/voidrender/homebrew-tap.git"

# The AUR key: prints the AUR's help text when the key is accepted.
ssh -i ~/.ssh/aur-deadwax aur@aur.archlinux.org help
```

## One-time setup

Publishing to crates.io uses trusted publishing, and the tap and the AUR each need a secret in the `deadwax` repository. Without its secret, the tap or AUR job logs a warning and skips publishing. The crates.io job behaves differently, as described below.

### crates.io

crates.io issues the workflow a short-lived token for each release through GitHub's OIDC, so no API token is stored in the repository. Trusted publishing can only be set up for a crate that already exists, so the first version goes up by hand:

1. Sign in to [crates.io](https://crates.io) with GitHub and verify your email address.
2. Under Account Settings → API Tokens, create a token with the `publish-new` scope.
3. Check out the latest release tag, so crates.io gets the same code as that release, and publish. If `main` has changes the tag lacks, cut a new release first and publish from its tag. Publishing `main` under an older version number would put different code on crates.io than the release with that number.

   ```sh
   git checkout vX.Y.Z    # the latest release tag
   cargo login
   cargo publish --locked
   ```

4. On the crate's page, open Settings → Trusted Publishing and add a GitHub publisher: owner `voidrender`, repository `deadwax`, workflow `release.yml`, environment `crates-io`.
5. Revoke the token from step 2.

Until the crate exists, the release job logs a warning and skips crates.io. Once it exists, a missing or wrong trusted publisher makes the crates.io job fail at authentication. The GitHub release, the tap and the AUR don't wait on that job, so they still update and crates.io falls behind. To recover, fix the publisher on crates.io and rerun the failed job. It publishes the tagged version.

### Homebrew tap

1. Create a public repository named `homebrew-tap` under the same owner as `deadwax`. It can start empty.
2. Create a fine-grained personal access token with access to that repository only, and the "Contents: Read and write" permission.
3. Save it as the `HOMEBREW_TAP_TOKEN` secret:

   ```sh
   gh secret set HOMEBREW_TAP_TOKEN
   ```

### AUR

1. Sign in to the AUR, or create an account.
2. Create an SSH key just for releases, without a passphrase, since the workflow can't type one:

   ```sh
   ssh-keygen -t ed25519 -N "" -C "deadwax releases" -f ~/.ssh/aur-deadwax
   ```

3. Add `~/.ssh/aur-deadwax.pub` under My Account → SSH Public Key on the AUR.
4. Save the private key as the `AUR_SSH_PRIVATE_KEY` secret:

   ```sh
   gh secret set AUR_SSH_PRIVATE_KEY < ~/.ssh/aur-deadwax
   ```

The first push creates the `deadwax` package on the AUR.

## By hand

The workflow's render steps are scripts you can run yourself. Run these from the Deadwax checkout, with `TAP` and `AUR` set to your clones of the tap and the AUR repository:

```sh
curl -fsSL -o deadwax.tar.gz https://github.com/voidrender/deadwax/archive/refs/tags/v0.2.0.tar.gz
sha=$(shasum -a 256 deadwax.tar.gz | cut -d' ' -f1)
scripts/release/render-formula.sh 0.2.0 "$sha" > "$TAP/Formula/deadwax.rb"
scripts/release/render-pkgbuild.sh 0.2.0 "$sha" > "$AUR/PKGBUILD"
(cd "$AUR" && makepkg --printsrcinfo > .SRCINFO)
```

Test the formula with:

```sh
brew install --build-from-source voidrender/tap/deadwax
brew test deadwax
brew audit --strict deadwax
```

On macOS the formula also builds `DeadwaxNotifier.app` with `scripts/install-macos-notifier.sh --build-only` and installs it to the formula's `libexec`. Deadwax looks for it there.
