# Setting up distribution

The release publishes the Homebrew formula for the commands. It does not
publish a cask. Use the installer for the Mac app.

## Release workflow and retry policy

A protected `v*` tag triggers `.github/workflows/release.yml`; editing the
workflow does not publish anything. The tag version must match `Cargo.toml`
and the recorded build must have clean source. Tags exclude `+build` metadata.
The workflow builds CLI archives and four native desktop targets: Apple
Silicon, Intel Mac, Linux x86_64 and Linux ARM64. The graphical Linux packages
use GNU libc; the separate CLI-only Linux archives use musl.

`packaging/desktop/release.py` prepares archives, checksums and target manifests.
The desktop feed requires all four targets from the same source, version and
schema, and verifies the archive bytes. Stable tags produce `updates.json`;
prerelease tags produce `updates-preview.json`, remain GitHub prereleases and
require explicit preview acceptance. GitHub's `latest` never names a prerelease,
so the preview feed also has one fixed address, the `channel-preview` release
(`releases/download/channel-preview/updates-preview.json`), which only moves
forward. `agentdocker desktop update` without `--feed` reads the stable feed,
plus that one on a prerelease installation or with `--local-preview`, and takes
the newer. A prerelease installation takes the next preview without new
consent; a stable one downloads a preview build only with `--local-preview`,
and `file://` sources always need that flag. On the preview channel, Gatekeeper
assesses a build signed with a Developer ID. An app marked `local-preview`
has an ad hoc signature and skips that assessment.

On a Mac, the updater checks the app’s signature. For a stable app with an ad
hoc signature it skips Gatekeeper only when the official stable feed names the
matching GitHub release archive and the size and checksum agree. A custom feed
installs such an app only with `--local-preview`.

A channel with nothing published (404) is reported as `published: false`, not
as a failure. Prereleases leave the stable latest-release endpoint and Homebrew
tap unchanged; older maintenance releases cannot move either backwards.

The release workflow attaches a build provenance attestation to every archive it
publishes.
`gh attestation verify <archive> --repo brandopakel/AgentDocker --signer-workflow brandopakel/AgentDocker/.github/workflows/release.yml`
confirms that an archive was built from this repository by that workflow; an
older archive without one fails the check. The SHA-256 file beside an archive is
published from the same place as the archive, so it catches a damaged download,
not a replaced one.

Assets are uploaded to a draft before publication. An upload failure leaves the
draft for a retry; an already published release is refused. Create releases
through the workflow, or leave a manually created release as a draft for it to
finish.

### Preview update channel

After a versioned prerelease publishes, the workflow copies its verified
`updates-preview.json` to this fixed URL:

```text
https://github.com/brandopakel/AgentDocker/releases/download/channel-preview/updates-preview.json
```

The `channel-preview` release is itself a prerelease with `latest=false` and
contains only the feed. Download URLs still name immutable versioned releases;
the stable latest-release endpoint and Homebrew tap remain unchanged. Clients
keep downloads manual and activation explicit. A stable installation must opt
into previews; an existing preview installation has already chosen that channel.
Until the first promotion, the channel URL returns 404.

The `channel-preview` tag stays at its first promotion's commit; later
promotions replace only the feed and its record. Use the feed's versioned URLs
and source identities, not the channel tag's commit, to identify a build.

Stable releases and prereleases publish CLI and desktop packages for macOS
and Linux on ARM64 and x86-64. The preview channel promotes only
`updates-preview.json` from a verified prerelease. Local test packages and
diagnostic artifacts stay out of release downloads.

The publisher checks the actual versioned release, source commit, four target
assets, sizes and available GitHub digests before copying the feed. Promotions
and repairs share the publication lock and compare semantic versions, so a
late older run cannot replace a newer preview. The release body records the
highest promoted version before upload; if clobber removes the old feed and the
upload fails, an older retry still cannot take over. A same-version retry must
use identical canonical feed bytes.
If the record names version N but the asset still contains N-1 (or is absent),
retry N: an N-1 retry deliberately reports `preserved_newer`. An empty feed asset
left in GitHub's `starter` state is repairable only by that exact recorded
version; unrelated or nonempty unfinished assets are refused.

If the versioned release is published but channel promotion fails, repair only
the channel from reviewed `main`:

```sh
gh workflow run preview-channel.yml --ref main -f release_tag="v<version>"
```

Use the tag of the already-published prerelease. This does not rebuild artifacts
or edit the versioned release. A new channel stays draft until its uploaded
feed verifies. Existing channel bodies/assets that do not match the publisher's
format are preserved and require investigation.

GitHub's release-by-tag endpoint only returns published releases. On a channel
404, the publisher also checks the authenticated release inventory for the
draft, across at most ten pages of 100 releases. Ambiguous matches, malformed
responses (including entries without a string tag name), lookup failures or a
larger inventory fail without changing any
release. This lets initial publication and interrupted-publication repair
verify uploaded draft assets before exposing the feed.

## The Homebrew tap

A "tap" is just a GitHub repository named `homebrew-<something>` with a
`Formula/` directory in it. That is the whole mechanism. The release generator
builds formula checksums from real archives and CI checks Ruby syntax.

The tap is [brandopakel/homebrew-tap](https://github.com/brandopakel/homebrew-tap).
Publishing needs the `HOMEBREW_TAP_REPOSITORY` repository variable
(`owner/homebrew-tap`) and the `HOMEBREW_TAP_TOKEN` secret on this repository.
The formula is available through:

```sh
brew tap brandopakel/tap
brew install agentdocker
```

The workflow validates the formula and publishes the download assets before
updating `Formula/agentdocker.rb` on the tap for the newest stable release.
Preview releases and older maintenance releases keep their downloadable
formula asset and leave the tap unchanged. When a tap is configured
(`HOMEBREW_TAP_REPOSITORY` is set) and a newest stable release cannot read or
push to it — or `HOMEBREW_TAP_TOKEN` is missing — the `Publish Homebrew after
release assets` job fails (`exit 1`) so the workflow does not read complete,
while the GitHub release itself and its `agentdocker.rb` asset remain
published.

Replacing the token, when it expires: make a *fine-grained* personal
access token at
<https://github.com/settings/personal-access-tokens/new>, scoped to
**only** `brandopakel/homebrew-tap`, with **Contents: read and write** —
it needs nothing from the AgentDocker repository — and then

```sh
gh secret set HOMEBREW_TAP_TOKEN
```

Typed at the prompt, or piped. Not `--body "<the token>"`: an argument
is visible to every process on the machine while the command runs, and
it stays in the shell history afterwards.

Prove that `HOMEBREW_TAP_TOKEN` can write to `HOMEBREW_TAP_REPOSITORY` before
tagging a stable release — and right after replacing the token — without
changing the tap:

```sh
gh workflow run tap-check.yml --ref main
```

**Check Homebrew tap** (`.github/workflows/tap-check.yml`) runs on `main` only
and performs a `git push --dry-run` against the tap's default branch via
`packaging/homebrew/publish_tap.py check`. It fails on a missing, expired,
revoked or read-only token while leaving the tap unchanged.

## Release checklist

### Before pushing a stable tag

1. Run **Native desktop** (`.github/workflows/desktop.yml`) manually on the
   release branch with `stable_mac_check` selected to confirm ad hoc Mac
   packaging without credentials.
2. Run **Clean Mac install** (`.github/workflows/mac-install.yml`) from `main`
   with the latest prerelease tag (`formula` off).
3. Run **Check Homebrew tap** (`gh workflow run tap-check.yml --ref main`) to
   prove `HOMEBREW_TAP_TOKEN` can write to `HOMEBREW_TAP_REPOSITORY` before
   publication. If it fails, replace `HOMEBREW_TAP_TOKEN` and rerun until green
   before pushing the tag.

### After pushing a stable tag

1. Wait for `.github/workflows/release.yml` — including `Publish Homebrew after
   release assets` — to finish green and verify the published assets and
   attestations.
2. Run **Clean Mac install** from `main` with the new stable tag and `formula`
   selected so both the direct installer and Homebrew are verified on both Mac
   architectures.

### Copying the formula to the tap by hand

If `Publish Homebrew after release assets` fails after the release assets are
published, the GitHub release remains live while the tap stays on the previous
version.

- **Who does it:** the repository maintainer with write access to
  `brandopakel/homebrew-tap` (updating the public tap is an outward-facing
  push and is never performed unilaterally without maintainer authorization).
- **How:**
  1. Download the verified `agentdocker.rb` asset and the four CLI `.sha256`
     files from the published release into a temporary directory and check
     Ruby syntax and checksums:
     ```sh
     tmp=$(mktemp -d)
     gh release download "v<version>" --repo brandopakel/AgentDocker \
       --pattern 'agentdocker.rb' --pattern 'agentdocker-*.tar.gz.sha256' --dir "$tmp"
     ruby -c "$tmp/agentdocker.rb"
     ```
     Confirm that the version and all four SHA-256 values in `agentdocker.rb`
     match the downloaded `.sha256` files.
  2. Clone `brandopakel/homebrew-tap`, copy `agentdocker.rb` into
     `Formula/agentdocker.rb`, review the diff, commit and push to the default
     branch:
     ```sh
     git clone https://github.com/brandopakel/homebrew-tap.git "$tmp/tap"
     cp "$tmp/agentdocker.rb" "$tmp/tap/Formula/agentdocker.rb"
     git -C "$tmp/tap" diff Formula/agentdocker.rb
     git -C "$tmp/tap" add Formula/agentdocker.rb
     git -C "$tmp/tap" commit -m "agentdocker v<version>"
     git -C "$tmp/tap" push
     ```
  3. Replace `HOMEBREW_TAP_TOKEN` if expired or mis-scoped, verify it with
     `gh workflow run tap-check.yml --ref main`, and run **Clean Mac install**
     from `main` with `v<version>` and `formula` selected.

## Every route, one installation

Mac builds are ad hoc signed and not notarized by Apple.

**macOS:** a copy of the app downloaded in a browser is marked by macOS as
downloaded and will not open until you allow it once in **System Settings →
Privacy & Security → Open Anyway**, following
[Apple's instructions](https://support.apple.com/102445). Company policy may
prevent that exception. The installer and Homebrew are not affected.

| Route | Command | What it installs | Updated by |
| --- | --- | --- | --- |
| Desktop, direct download | `curl -fsSL …/install.sh \| sh` (default on macOS; `AGENTDOCKER_INSTALL=desktop` on Linux) | Downloads the verified desktop archive and runs the app's own installer from inside it: retained versions with rollback, launchers in `~/.local/bin`, the app in Applications | `agentdocker desktop update` |
| Commands, direct download | `AGENTDOCKER_INSTALL=cli` with the same script (default on Linux) | The two commands into `~/.local/bin`, `agentd` a hard link to `agentdocker`; refuses to write over links a managed installation owns | Run the script again |
| Homebrew formula | `brew install brandopakel/tap/agentdocker` | The two commands and an optional `brew services` daemon | `brew upgrade agentdocker` |
| Local build | `make install` / `agentdocker desktop install --from` | The same managed installation as the desktop route | `agentdocker desktop update` or another local install |

A release without a desktop archive has no desktop zip; the script says so and
installs the commands instead, unless a version was pinned, in which case it
fails rather than guess.

After an install, update or rollback changes the active desktop release, the
installer automatically prunes unused owned builds under its installation lock.
It keeps the active and rollback builds, every running build with a lifetime pin,
legacy builds without the pin contract, unrecognized directories and the build
providing the visible Mac launcher. An installed user service preserves all
builds because it may reference their binaries. Cleanup checks content hashes
and holds removal pins through deletion. Preview and unchanged installs do not
prune. A cleanup failure appears in the install report's `retention` field and
does not undo or fail a successful activation; `desktop prune --preview` can
inspect what remains. `desktop prune --keep N` retains additional builds for
that manual operation; a later activation again keeps only protected builds.

On a Mac, the same change leaves Launch Services knowing only the app in
Applications as AgentDocker, so `open -a AgentDocker`, Spotlight and the Dock
open the installed release rather than a retained one. Each retained build and
each downloaded update payload is unregistered (`lsregister -u`) and the
visible app is registered last; the active build's own copy, which that app
runs, stays known until another release is active. Pruning and uninstall
unregister what they remove, and uninstall every retained build too. The
report's `launch_services` field lists what the whole command registered and
unregistered and any failure, which never undoes the change; the calls share
one minute, so a stalled Launch Services cannot hold the installation for
longer. A trial `--prefix` leaves Launch Services alone.

## Optional Apple Developer ID and notification acceptance

The app has its icon and native notification-routing implementation. A failed
notification post retains its inbox message; it does not prove the user saw a
notification or that a click will route correctly. Notification authorization
and bundle registration are separate from signing, so a signature alone does
not establish posting or navigation. Actual Notification Center clicks must open
the right destination while the app is active, backgrounded or closed, including
retained drafts and expired targets.

The packaging pipeline accepts `--identity` and `--notary-profile` through
`packaging/desktop/package.py`. Leave all six variables unset for an ad hoc
signature. To sign with a Developer ID and notarize the app, set all six.
An empty certificate password is allowed. A partial configuration stops the build.

| Secret | Content |
| --- | --- |
| `MACOS_CERTIFICATE_BASE64` | Base64 of the exported `.p12` certificate and private key |
| `MACOS_CERTIFICATE_PASSWORD` | Certificate export password; an empty password is supported |
| `MACOS_SIGNING_IDENTITY` | Full `Developer ID Application: …` identity |
| `MACOS_NOTARY_KEY` | App Store Connect team API private key, including PEM delimiters |
| `MACOS_NOTARY_KEY_ID` | API key ID |
| `MACOS_NOTARY_ISSUER` | Team API issuer ID |

The Mac job checks the configuration before building. With a Developer ID,
the certificate password variable must be present even if its value is empty.

With all six variables set, packaging creates a temporary private keychain and
notarization profile, imports the certificate, then signs and notarizes the
package. It restores the
original keychain settings and removes the temporary keychain even if packaging
fails. Credential files are private and are never release artifacts. The jobs
use ephemeral GitHub-hosted Mac runners.

For a Developer ID build, verify signing, notarization, stapling and Gatekeeper
on the app unpacked from the release ZIP on an independent Mac.

To test the stable ad hoc path before tagging, run **Native desktop** manually
on a branch with a stable version and select `stable_mac_check`. The read-only
jobs package both Mac targets with no credentials and print the manifests.
They do not publish files.

Run **Clean Mac install** from main with the latest prerelease tag before
tagging a stable release. After publishing and updating the tap, run it again
with the stable tag and `formula` selected. Both Mac jobs require Gatekeeper
assessments to be enabled. They check for quarantine marks on the installed
files and links, verify the version, and capture the app window after 15
seconds. A separate copy marked as a browser download must be rejected.
If a runner cannot show a window, the check fails and the launch needs a
manual check on a Mac.

Disk-image creation allows at most three attempts when `hdiutil` exits 1 with
the exact `create failed - Resource busy` diagnostic, waiting two then four
seconds. Each creation attempt and final image verification has a 180-second
timeout. Other failures stop packaging. A completed image must pass
`hdiutil verify` before publication.

The packager retains attempt status, duration and the last 64 KiB of each output
stream in `OUTPUT-dmg-create.json`, outside the temporary package directory.
Use a fresh output prefix; existing diagnostics are never overwritten. The
optional `--dmg-diagnostics` selects another fresh path. Desktop CI retains this
report even on failure; the manifest records the attempt count and whether
recovery was needed.

## Windows portable preview

The Windows packaging path targets `x86_64-pc-windows-msvc`. It builds a ZIP
with `agentdocker-ui.exe`, `agentdocker.exe` and `agentd.exe` together in the
`AgentDocker` folder, build metadata, licenses and opening instructions.
`agentd.exe` is a byte-identical copy of `agentdocker.exe`, the daemon when
invoked by that name: a ZIP holds no links, and Windows installs keep it a
copy. The
packager checks native-build hashes again after copying and the PE x64 executable
headers before publishing the directory. The manifest and sidecar checksum
identify the exact archive; the preview is unsigned, without Authenticode.
Windows ARM64 is not supported.

On a native Windows build host, from the repository root in PowerShell:

```powershell
New-Item -ItemType Directory -Force artifacts | Out-Null
python scripts/build_native.py --target x86_64-pc-windows-msvc > artifacts/native-build.json
python scripts/windows_package_smoke.py --native-manifest artifacts/native-build.json --output artifacts/windows-desktop-package
```

The supplied build manifest must match the source-input and executable hashes
in the binary directory's manifest. The Windows workflow runs this trial before
exposing its `windows-desktop-preview-x86_64` artifact. It verifies the ZIP,
extracts it outside the checkout into a path containing spaces and Unicode,
verifies every executable against the manifest, removes the original staging
payload, and runs the daemon/CLI/terminal and fresh-home GUI trial on those
extracted files. The smoke's executable hashes must match the archive's hashes.
A checksum, runner trial and CI artifact do not establish publisher
authentication or clean-machine or provider acceptance.

Optional per-user Task Scheduler startup is described in
[the Windows port](WINDOWS-PORT.md#services). The package instructions require
finishing managed work, quitting the app, uninstalling an enabled task with
`daemon uninstall`, and stopping the daemon before moving or replacing its
folder. Extraction alone does not install a startup task.

The native Windows workflow also accepts `hosted_tag` and `hosted_source` for an
immutable published preview. `scripts/windows_hosted_smoke.py` verifies the tag,
GitHub asset digests, checksum, archive layout and executable provenance before
running a fresh private-prefix installation, the default installed preview
feed, and installed daemon and connector service lifecycles. It confirms stable
and the Homebrew tap are unchanged and preserves failed scratch. With no
baseline this covers first installation and current-version feed discovery. An
optional older `baseline_tag`/`baseline_source` must support native
installation contract 2; the trial then requires an actual hosted update,
rollback and reapply. A portable-only older release is refused before
execution.

## Preview releases

Versioned published releases are immutable.

Releases carry a state schema version and a delivery ledger version. A release
cannot replace one with a newer schema, and package rollback to an older schema
refuses before changing the selected binaries. Never restore an older
delivery ledger over acknowledged input; use isolated state for an
older-version trial. Matching schema versions alone do not establish
compatibility for another release.

Native Codex launch, managed secret input and live replacement are
experimental.

Before announcing a preview, download its macOS and Linux archives and
checksums, verify their provenance and test the installer with the explicit
release tag. Check that GitHub’s latest stable release, the stable update feed
and the Homebrew tap have not changed. Record the first launch and restart
results for each published platform.
