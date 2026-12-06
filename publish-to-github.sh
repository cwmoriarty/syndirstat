#!/usr/bin/env bash
set -euo pipefail

DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
CPAN_REPO="/Users/cwm/Documents/dev/cwmoriarty"

echo "======================================================"
echo " Syncing SynDirStat v2.0.0 to distribution repo (${CPAN_REPO})"
echo "======================================================"

# Sync application source (root-anchored excludes keep web/index.html intact)
rsync -av --delete \
  --exclude '/.git' \
  --exclude '/.github' \
  --exclude '/.superpowers' \
  --exclude 'node_modules' \
  --exclude '__pycache__' \
  --exclude '*.pyc' \
  --exclude '/target' \
  --exclude '/build' \
  --exclude '/web/dist' \
  --exclude '/packages' \
  --exclude '/repository' \
  --exclude '/packages.json' \
  --exclude '/index.html' \
  --exclude '/publish-to-github.sh' \
  "${DIR}/" "${CPAN_REPO}/syndirstat/"

# Sync packages and repository feeds (never touches ${CPAN_REPO}/README.md)
rsync -av --delete "${DIR}/packages/syndirstat/" "${CPAN_REPO}/packages/syndirstat/"
rsync -av --delete "${DIR}/repository/" "${CPAN_REPO}/repository/"
cp "${DIR}/packages.json" "${CPAN_REPO}/packages.json"
cp "${DIR}/index.html" "${CPAN_REPO}/index.html"
cp "${DIR}/run-local.sh" "${CPAN_REPO}/run-local.sh"

cd "${CPAN_REPO}"
git add packages.json index.html packages/syndirstat/ repository/ syndirstat/ run-local.sh .github/workflows/syndirstat-build.yml .github/workflows/syndirstat-publish.yml
if git diff --staged --quiet; then
    echo ">>> Everything in ${CPAN_REPO} is already up to date with origin/main."
else
    git commit -m "Update SynDirStat v2.0.0 distribution and packages"
    git push origin main
    echo ">>> Pushed updates to GitHub (cwmoriarty/cwmoriarty)."
fi
