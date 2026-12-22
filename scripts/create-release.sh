#!/usr/bin/env bash
# Opens a pull request with the new version, waits for its merge and tags
# it. nixbot publishes the release for the tag, see nix/android-publish.
set -euo pipefail

repo=tincr/tincr
url=git@github.com:$repo
version=${1:-}
if [[ ! $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "USAGE: $0 X.Y.Z" >&2
  exit 1
fi
tag=v$version
branch=release-$version

cd "$(dirname "${BASH_SOURCE[0]}")/.."
if git ls-remote --exit-code --tags "$url" "$tag" >/dev/null; then
  echo "$tag exists already" >&2
  exit 1
fi

# A worktree of its own, whatever state the checkout is in.
tree=$(mktemp -d)
trap 'git worktree remove --force "$tree"' EXIT
git fetch "$url" main
git worktree add --detach "$tree" FETCH_HEAD
cd "$tree"

old=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml)
if [[ $(printf '%s\n' "$old" "$version" | sort -V | tail -n 1) != "$version" ]]; then
  echo "$version is older than $old" >&2
  exit 1
fi

# The first release has the version that is in Cargo.toml already.
if [[ $old != "$version" ]]; then
  sed -i "s/^version = \".*\"$/version = \"$version\"/" Cargo.toml
  for crate in tincd tinc-tools; do
    sed -i "/^name = \"$crate\"$/{n;s/.*/version = \"$version\"/}" Cargo.lock
  done
  git commit -am "release $version"
  git push "$url" "HEAD:refs/heads/$branch"
  pr=$(gh pr create --repo "$repo" --base main --head "$branch" --label merge-queue \
    --title "Release $version" --body "Tagged as $tag once merged." | grep -o 'https://[^ ]*/pull/[0-9]*')
  echo "Waiting for $pr to be merged"
  while state=$(gh pr view "$pr" --json state --jq .state) && [[ $state != MERGED ]]; do
    if [[ $state == CLOSED ]]; then
      echo "$pr was closed" >&2
      exit 1
    fi
    sleep 30
  done
  git fetch "$url" main
  git checkout --detach FETCH_HEAD
fi

git push "$url" "HEAD:refs/tags/$tag"
echo "nixbot publishes https://github.com/$repo/releases/tag/$tag"
