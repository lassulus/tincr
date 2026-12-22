# shellcheck shell=bash
# Body of the effect in default.nix, which sets the upper-case variables.
set -euo pipefail

work=$(mktemp -d)
export GH_REPO=tincr/tincr GH_TOKEN KS_PASS
GH_TOKEN=$(readSecretString git .token)
KS_PASS=$(readSecretString fdroid .password)
readSecretString fdroid .apk_keystore | base64 -d >"$work/apk.p12"
readSecretString fdroid .repo_keystore | base64 -d >"$work/repo.p12"

apk="$work/tincr.apk"
apksigner sign --ks "$work/apk.p12" --ks-pass env:KS_PASS --out "$apk" "$APK"

# F-Droid. gh-pages is one commit with one APK.
pages="$work/pages"
git worktree add --orphan -b pages "$pages"
mkdir -p "$pages/repo" "$pages/metadata"
cp "$apk" "$pages/repo/tincr.apk"
cp "$METADATA" "$pages/metadata/io.github.tincr.yml"
cd "$pages"
(
  umask 077
  cat >config.yml <<EOF
repo_url: https://tincr.github.io/tincr/repo
repo_name: tincr
repo_description: Releases of tincr.
repo_keyalias: repo
keystore: $work/repo.p12
keystorepass: {env: KS_PASS}
keypass: {env: KS_PASS}
keydname: CN=tincr
apksigner: $(command -v apksigner)
EOF
)
fdroid update
touch .nojekyll
git add .nojekyll metadata repo
git -c user.name=nixbot -c user.email=nixbot@thalheim.io commit -qm "F-Droid repository, tincr $TAG"
git push -f origin pages:gh-pages

# Obtainium. The release exists already after a restart, or if the tag was
# made on GitHub.
if gh release view "$TAG" >/dev/null 2>&1; then
  gh release upload "$TAG" "$apk" --clobber
else
  gh release create "$TAG" "$apk" --verify-tag --title "tincr $TAG" --generate-notes
fi
