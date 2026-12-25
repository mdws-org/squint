# Releasing

Releases are built on a Mac with Xcode. The engine, the application and the
update archives all come from one clean checkout of the tag being released.

## Before the build

A version bump touches five places, and CI fails if they disagree:

- `core/Cargo.toml`, the `version` field
- `core/Cargo.lock`, the `squint-core` entry (the `--locked` gate reads it)
- `core/fuzz/Cargo.lock`, the same entry, since the fuzz crate depends on the engine by path
- `app/project.yml`, `MARKETING_VERSION`
- `app/project.yml`, `CURRENT_PROJECT_VERSION` (an integer, one higher each time)

## Build

```
git clone https://github.com/mdws-org/squint.git && cd squint && git checkout <tag>
cd app
xcodegen
xcodebuild -project Squint.xcodeproj -scheme Squint -configuration Release -derivedDataPath build
sh ../tools/sign-release.sh build/Build/Products/Release/Squint.app \
    "Developer ID Application: Benjamin Meadows" squint-notary \
    ~/Library/Keychains/mdws-signing.keychain-db
```

Do not send `xcodegen`'s output to `/dev/null`. It has failed on invalid YAML
while `xcodebuild` went on to succeed against the previous `Info.plist`, so the
build reported success and shipped the old menu titles. Any string containing a
colon must be quoted.

`sign-release.sh` signs Sparkle's five nested pieces inside out and the application last, each with the hardened runtime and a timestamp, verifies every seal, submits the bundle to Apple's notary service and waits, staples the ticket, and finishes with `spctl`, which must answer `accepted` with `source=Notarized Developer ID`. Nothing after this step may modify the bundle: the archives are built from the stapled bundle, and a zip made before stapling ships without the ticket.

Do not sign with `--deep`. It is discouraged by Apple and refused by notarization for an application that embeds a framework, which is why the script names each piece.

`SIGN_ONLY=1` in the environment stops the script after verification. A new certificate, a new build machine, or a keychain that might prompt can all be proven that way without spending a notarization.

Then the two archives, from the same stapled bundle. The zip is what Sparkle downloads; it cannot be stapled itself, and the ticket travels inside it on the bundle. The dmg is what a person downloads, so it is signed, notarized and stapled in its own right, and its hash is taken only after stapling, which changes the file:

```
KC=~/Library/Keychains/mdws-signing.keychain-db
ditto -c -k --keepParent build/Build/Products/Release/Squint.app Squint-<version>.zip
mkdir dmgroot && cp -R build/Build/Products/Release/Squint.app dmgroot/
ln -s /Applications dmgroot/Applications
hdiutil create -volname "Squint <version>" -srcfolder dmgroot -format UDZO Squint-<version>.dmg
codesign --force --timestamp --keychain "$KC" --sign "Developer ID Application: Benjamin Meadows" Squint-<version>.dmg
xcrun notarytool submit Squint-<version>.dmg --keychain-profile squint-notary --keychain "$KC" --wait
xcrun stapler staple Squint-<version>.dmg
spctl -a -vv -t open --context context:primary-signature Squint-<version>.dmg
shasum -a 256 Squint-<version>.dmg Squint-<version>.zip
```

`spctl` must answer `accepted` with `source=Notarized Developer ID` for the dmg as well. An unsigned dmg is accepted by notarization and staples without complaint, and still answers `rejected` with `no usable signature`: notarization looks at the application inside, `spctl` at the container.

## Sign the update and write the appcast

Sparkle will not install an archive it cannot verify. The private key is not on
any build machine; fetch it for this one command and remove it afterwards.

```
export OP_SERVICE_ACCOUNT_TOKEN="$(cat ~/.config/architect/secrets/op-sa-fleet-token)"
umask 077
op document get "squint Sparkle EdDSA signing key" --vault Fleet --out-file /tmp/sparkle.key
mkdir -p releases && cp Squint-<version>.zip releases/
<sparkle-tools>/bin/generate_appcast --ed-key-file /tmp/sparkle.key \
    --download-url-prefix https://github.com/mdws-org/squint/releases/download/v<version>/ \
    releases/
rm -P /tmp/sparkle.key
```

`generate_appcast` writes `releases/appcast.xml`. Publish the release first,
then copy that file to the repository root and push it on `main`. An entry
naming a download that does not exist yet is worse than no entry, and the feed
URL in the application reads the file from `main`, so the appcast is the last
thing to move.

`generate_appcast` writes the whole file, including a `sparkle:hardwareRequirements`
line taken from the binary it signed. A build made on an Apple silicon Mac says
`arm64`, and an Intel Mac is then never offered that update. That is correct for
what is being shipped; it becomes wrong the day a release is built universal,
and the appcast is where it will show.

The Sparkle tools are in the release tarball at
`https://github.com/sparkle-project/Sparkle/releases`, matching the version
pinned in `app/project.yml`. The 2.9.6 tarball is sha256
`52bf9e88cdd972fc0c81501377a880e90d47031bd8ca5462488f843e2609e192`.

## Checking what the Sparkle pin resolved to

The project file is generated, so `Package.resolved` is not in the repository
and `xcodebuild` writes a fresh one on every build. Read it after a build and
compare it against the revision recorded here; a version tag can be moved, a
revision cannot.

```
cat app/Squint.xcodeproj/project.xcworkspace/xcshareddata/swiftpm/Package.resolved
```

2.9.6 resolves to revision `ac2def288cbff5cfc7df3ffef6abdf45b72bcb0a`.

## Publish

```
gh release create v<version> --target <full 40-character SHA> \
    --title "Squint <version>" --notes-file notes.md \
    Squint-<version>.dmg Squint-<version>.zip
```

A short SHA is rejected as an invalid target. Releases before 0.7.1 were
pre-releases because they were unsigned and macOS blocked the first launch.
0.7.1, the first signed build, was held as a pre-release until an installed
earlier build had taken it through Check for Updates, because it was the first
update to cross from an ad-hoc signature to a Developer ID one; Sparkle allows
that when the EdDSA key is unchanged, and it did. `--prerelease` is now for a
release that has a specific reason to be held, not the default.

## The Homebrew cask

`mdws-org/homebrew-tap` holds `Casks/squint.rb`, which the site's install line uses. After publishing, set its `version` and `sha256` to the release's and open a pull request there; the `sha256` is the published dmg's, taken by downloading it from the release, not from the build directory. The cask has `auto_updates true`, so an installed copy updates through Sparkle whatever the cask says, but a new `brew install` gets the cask's version.

## The command-line packages

Publishing a release runs the `cli` workflow, which attaches the Linux and Windows archives, a `.deb` for each Linux architecture and `squint-cli-SHA256SUMS.txt`. Wait for that run to finish and check the release lists all of them; nothing below can be done before the sums are served.

```
sh packaging/bump.sh <version>
```

That reads the sums from the release and rewrites the four manifests under `packaging/`. Commit the result in this repository, then carry each one to where it is read:

- **Homebrew:** copy `packaging/homebrew/squint-cli.rb` to `Formula/squint-cli.rb` in `mdws-org/homebrew-tap`, in the same pull request as the cask. The formula is Linux only, and is named `squint-cli` because a formula named `squint` would be chosen over the cask by `brew install mdws-org/tap/squint`.
- **Scoop:** copy `packaging/scoop/squint.json` to `bucket/squint.json` in `mdws-org/scoop-bucket`.
- **AUR:** copy `packaging/aur/PKGBUILD` and `packaging/aur/.SRCINFO` into a clone of `ssh://aur@aur.archlinux.org/squint-cli-bin.git` and push. `.SRCINFO` must match `makepkg --printsrcinfo`; `bump.sh` writes both from the same values, and an Arch machine can confirm it.
- **winget:** copy `packaging/winget/mdws.Squint/<version>/` to `manifests/m/mdws/Squint/<version>/` in a fork of `microsoft/winget-pkgs` and open a pull request there. Their validation installs the package on Windows, which nothing here does.

The `.deb` is built and attached by the workflow, which also installs it and runs the installed binary, so there is nothing to do for it by hand. `tools/build-deb.sh` reads the newest glibc version the binary asks for and writes it into `Depends`, so a newer build image raises the floor in the package without an edit here. When that floor moves, correct the glibc line in the README.

## The site

`site/` is served at https://squint.thebenmeadows.com/ by a Cloudflare Pages project that deploys `main` with `site` as its output directory and no build step. The two pages are edited by hand, and they state facts a release can change: the menu entries and the formats each one accepts, the pixel sizes of the email and social copies, what the two editions differ in, and the measurement against ImageOptim.

After publishing, read `site/index.html` and `site/details.html` against the README and correct what the release changed. `site/media/window-full.webp` is a capture of the window with its tabs and row text; retake it when either changes, on files that are free to publish.

Check the result on the live site, not in the repository: fetch the changed file from squint.thebenmeadows.com and compare it with `site/`. The zone in front of Pages caches the stylesheet and script for 5 minutes and media for a day, per `site/_headers`, so a replaced image can take a day to appear.

## One-time signing setup on the build machine

The Developer ID Application certificate and its private key live in `~/Library/Keychains/mdws-signing.keychain-db` on svk, not in the login keychain. The private key was generated there and is escrowed in 1Password as `squint Developer ID private key` in the Fleet vault; the certificate is issued by Apple against the CSR from that key and can be reissued from the portal if lost, but the key cannot.

Installing the pair, once:

```
KC=~/Library/Keychains/mdws-signing.keychain-db
security import ~/squint-signing/developerid.key -k "$KC" -T /usr/bin/codesign -T /usr/bin/security
security import ~/squint-signing/developerid.cer -k "$KC" -T /usr/bin/codesign
curl -O https://www.apple.com/certificateauthority/DeveloperIDG2CA.cer
security import DeveloperIDG2CA.cer -k "$KC"
security find-identity -v -p codesigning "$KC"
```

The identity must appear as valid. `find-identity` reports no valid identity at all, with the key and certificate both imported and matching, until Apple's `Developer ID Certification Authority` (G2) intermediate is in the same keychain; Xcode does not put it anywhere that `security` searches. `security verify-cert -c developerid.cer -k "$KC" -p codeSign` confirms the chain.

`codesign` in a session with no window server cannot answer a keychain prompt, and fails as `errSecInternalComponent`. The keychain is unlocked and its key's partition list is set once so that no prompt is raised. The password is piped from 1Password to each command's standard input, so it never appears on a command line, where any process on the machine could read it:

```
# The item is 'MDWS Dev Signing — self-signed code-sign cert (svk+btm)'; it is
# addressed by ID so a renamed title cannot break a release, and the password is
# its attached file, not a field.
KEYCHAIN_PW_REF='op://Fleet/rimse6i35takecjdcilqb6j7xa/keychain-pass'
op read "$KEYCHAIN_PW_REF" | security unlock-keychain "$KC"
op read "$KEYCHAIN_PW_REF" | security set-key-partition-list -S apple-tool:,apple:,codesign: -s "$KC"
```

Both commands read the password from standard input when `-p` or `-k` is left out. `set-key-partition-list` labels that prompt `(deprecated)` and still accepts it (macOS 27.3).

Unlocking is needed again in each new session; the partition list persists.

## Notary credentials

Notarization authenticates with an App Store Connect API key: an Issuer ID, a Key ID, and a `.p8` file that App Store Connect lets you download exactly once. The key is a Team key, generated at App Store Connect under Users and Access, Integrations, App Store Connect API, with the Developer role, which is all notarization needs; the first visit asks for access to the API and acceptance of its terms before the Team Keys tab exists. All three values live in the Fleet vault as `squint App Store Connect API key`. They are stored into the signing keychain under the profile name the script expects, and `store-credentials` checks them against Apple before it saves anything:

```
xcrun notarytool store-credentials squint-notary \
    --key ~/squint-signing/AuthKey_<KEYID>.p8 --key-id <KEYID> --issuer <ISSUER> \
    --keychain ~/Library/Keychains/mdws-signing.keychain-db
```

`xcrun notarytool history --keychain-profile squint-notary --keychain "$KC"` confirms the profile works before a release depends on it.

## The Mac App Store edition

The `SquintStore` target is built, signed for the store and packaged by `tools/build-store.sh`. It shares the version settings with the edition on the releases page, so a release bumps both at once. Run it on svk after unlocking the signing keychain as described above:

```
KC=~/Library/Keychains/mdws-signing.keychain-db
sh tools/build-store.sh ~/squint-signing/squint-app-store.provisionprofile \
    <Apple Distribution SHA-1> <Mac Installer Distribution SHA-1> "$KC"
```

The script refuses a profile issued for another bundle identifier. It writes `app/build/Squint-<version>-appstore.pkg`, which installs `/Applications/Squint Image Optimizer.app`, so it never collides with the full edition's `Squint.app`. Over SSH, `productbuild` prints four `write: Permission denied` lines to stderr and still exits 0; the package it writes is complete, and `pkgutil --check-signature` and App Store Connect validation both pass on it. With `ASC_KEY_ID`, `ASC_ISSUER_ID` and `API_PRIVATE_KEYS_DIR=~/squint-signing` set, App Store Connect also validates the package. Uploading needs `UPLOAD=1` in addition, and it is a separate decision from building.

The two certificates are issued against keys generated on svk in `~/squint-signing/` (`appstore-distribution.key`, `appstore-installer.key`) and escrowed in the Fleet vault as `squint App Store distribution private key` and `squint Mac Installer distribution private key`. Install each pair once, as for the Developer ID pair:

```
security import ~/squint-signing/appstore-distribution.key -k "$KC" -T /usr/bin/codesign -T /usr/bin/security
security import ~/squint-signing/appstore-distribution.cer -k "$KC" -T /usr/bin/codesign
security import ~/squint-signing/appstore-installer.key -k "$KC" -T /usr/bin/productbuild -T /usr/bin/security
security import ~/squint-signing/appstore-installer.cer -k "$KC" -T /usr/bin/productbuild
op read "$KEYCHAIN_PW_REF" | security set-key-partition-list -S apple-tool:,apple:,codesign: -s "$KC"
security find-identity -v "$KC"
```

Both identities must appear as valid. If either does not, import the Apple intermediate named in the certificate's issuer (`openssl x509 -in <cert> -inform der -noout -issuer`) from https://www.apple.com/certificateauthority/ into the same keychain.

### Submitting the build

The App Store Connect API key on svk has the Developer role. It validates and uploads a package and reads the app's records; creating or editing a version with it is answered `403`. Everything after the upload is done by a person signed in at https://appstoreconnect.apple.com/ in a browser:

1. On the app's page, add a macOS version with the new version number.
2. Paste the What's New text from `docs/app-store/listing.md`, and check the Marketing URL against the same file.
3. Under Build, choose Add Build and pick the uploaded build. It is offered once Apple has finished processing the upload, which takes some minutes.
4. Check that the release option is "Manually release this version", then Save.
5. Add for Review, then Submit for Review.

The version then reads `WAITING_FOR_REVIEW` in `GET /v1/apps/<app id>/appStoreVersions`, which the key can read. Approval does not put it on sale: because the release is manual, someone presses Release This Version on the version's page after Apple's approval email arrives.

Write the What's New text into `docs/app-store/listing.md` in the same change as the version bump, so the text submitted is the text in the repository.

## Keys

The EdDSA key that signs updates lives in 1Password, in the Fleet vault, as
`squint Sparkle EdDSA signing key`. Its public half is `SUPublicEDKey` in
`app/project.yml`, compiled into every build. Losing the private key means no
existing installation can be updated again: every user would have to download a
new build by hand. It is worth more than any single release.
