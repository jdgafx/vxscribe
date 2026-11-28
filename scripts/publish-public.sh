#!/usr/bin/env bash
# Publish a development branch's tree to the public `main` as one new commit.
#
#   scripts/publish-public.sh [--source <ref>] [--message <msg>] [--push] [--remote <name>]
#
# Public `main` has its own history, unrelated to the development branch. This script takes the
# exact tree of --source (default: feat/chrome-extension), scans it, and only if the scan is clean
# commits that tree on top of the local branch `public-main` (created as a root commit the first
# time). With --push it then pushes `public-main` to <remote> (default: origin) as `main`.
# Files deleted on the source branch are deleted on public main too (the whole tree is copied).
#
# The scan fails closed. It stops the publish if any of these finds something in the tree:
#   1. gitleaks (required) with this repository's .gitleaks.toml;
#   2. a value check: every value in the files listed in VX_PUBLISH_SECRET_FILES (colon-separated;
#      KEY=VALUE env files or JSON such as secrets.json) must not appear anywhere in the tree.
#      ~/.config/universal-vxscribe/secrets.json is always checked when it exists;
#   3. a deny list: one extended regex per line in VX_PUBLISH_DENY_FILE (default
#      ~/.config/vxscribe-publish/deny.txt), for names, emails or domains that must stay private.
#      The file must exist; it is kept outside the repository so the list itself stays private.
# Values and matches are never printed, only the file they were found in.
set -euo pipefail

SOURCE=feat/chrome-extension
MESSAGE=""
PUSH=0
REMOTE=origin
while [ $# -gt 0 ]; do
  case "$1" in
    --source) SOURCE=$2; shift 2 ;;
    --message) MESSAGE=$2; shift 2 ;;
    --push) PUSH=1; shift ;;
    --remote) REMOTE=$2; shift 2 ;;
    -h|--help) sed -n '2,21p' "$0"; exit 0 ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
done

die() { echo "publish-public: $*" >&2; exit 1; }
command -v gitleaks >/dev/null || die "gitleaks is not installed; refusing to publish without a secret scan"
command -v python3 >/dev/null || die "python3 is required for the value check"

REPO=$(git rev-parse --show-toplevel)
cd "$REPO"
SRC_COMMIT=$(git rev-parse --verify "$SOURCE^{commit}") || die "no such source ref: $SOURCE"
TREE=$(git rev-parse "$SRC_COMMIT^{tree}")
DENY_FILE=${VX_PUBLISH_DENY_FILE:-${XDG_CONFIG_HOME:-$HOME/.config}/vxscribe-publish/deny.txt}
[ -r "$DENY_FILE" ] || die "deny list not found: $DENY_FILE (create it, one regex per line)"

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
mkdir "$WORK/tree"
git archive "$TREE" | tar -x -C "$WORK/tree"
git show "$TREE:.gitleaks.toml" > "$WORK/gitleaks.toml" 2>/dev/null || die "the source tree has no .gitleaks.toml"

echo "Scanning $(git rev-parse --short "$SRC_COMMIT") ($SOURCE)..."
if ! gitleaks dir --no-banner --redact -c "$WORK/gitleaks.toml" -f csv -r "$WORK/gitleaks.csv" "$WORK/tree" >/dev/null 2>&1; then
  echo "gitleaks findings (redacted):" >&2
  python3 -I -c 'import csv,sys
for r in csv.DictReader(open(sys.argv[1])): print("  ", r["RuleID"], r["File"].replace(sys.argv[2]+"/",""), "line", r["StartLine"])' \
    "$WORK/gitleaks.csv" "$WORK/tree" >&2
  die "gitleaks found possible secrets; nothing was published"
fi
echo "  gitleaks: clean"

SECRET_FILES="${VX_PUBLISH_SECRET_FILES:-}"
[ -f "$HOME/.config/universal-vxscribe/secrets.json" ] && SECRET_FILES="$SECRET_FILES:$HOME/.config/universal-vxscribe/secrets.json"
python3 -I - "$WORK/tree" "$SECRET_FILES" "$DENY_FILE" <<'PY' || die "value or deny-list check failed; nothing was published"
import json, os, re, sys
root, files, deny_file = sys.argv[1], [f for f in sys.argv[2].split(":") if f], sys.argv[3]
vals = {}
def add(label, v):
    if isinstance(v, str):
        v = v.strip().strip('"').strip("'")
        if len(v) >= 12 and not v.startswith(("http://", "https://", "/", "127.")):
            vals[v.encode()] = label
def walk(label, o):
    if isinstance(o, dict):
        for k, v in o.items(): walk(f"{label}.{k}", v)
    elif isinstance(o, list):
        for v in o: walk(label, v)
    else:
        add(label, o)
for f in files:
    if not os.path.isfile(f):
        sys.exit(f"secret file not found: {f}")
    text = open(f, errors="replace").read()
    try:
        walk(os.path.basename(f), json.loads(text))
    except ValueError:
        for line in text.splitlines():
            line = line.strip()
            if line and not line.startswith("#") and "=" in line:
                k, v = line.split("=", 1)
                add(f"{os.path.basename(f)}:{k.replace('export ', '').strip()}", v)
deny = [re.compile(l.strip().encode(), re.I) for l in open(deny_file) if l.strip() and not l.startswith("#")]
bad = 0
for dirpath, _, names in os.walk(root):
    for n in names:
        p = os.path.join(dirpath, n)
        data = open(p, "rb").read()
        rel = os.path.relpath(p, root)
        for v, label in vals.items():
            if v in data:
                print(f"  value of {label} found in {rel}", file=sys.stderr); bad += 1
        for i, rx in enumerate(deny, 1):
            if rx.search(data):
                print(f"  deny-list pattern #{i} matches in {rel}", file=sys.stderr); bad += 1
print(f"  value check: {len(vals)} values from {len(files)} file(s); deny list: {len(deny)} pattern(s)")
sys.exit(1 if bad else 0)
PY
echo "  value and deny-list check: clean"

PARENT=$(git rev-parse -q --verify refs/heads/public-main || true)
if [ -n "$PARENT" ] && [ "$(git rev-parse "$PARENT^{tree}")" = "$TREE" ]; then
  echo "public-main already has this tree; nothing to commit"
else
  [ -n "$MESSAGE" ] || MESSAGE="VX Scribe: update to $(git rev-parse --short "$SRC_COMMIT")"
  NEW=$(git commit-tree "$TREE" ${PARENT:+-p "$PARENT"} -m "$MESSAGE")
  git update-ref refs/heads/public-main "$NEW" ${PARENT:+"$PARENT"}
  echo "public-main -> $(git rev-parse --short "$NEW") ($MESSAGE)"
fi

if [ "$PUSH" = 1 ]; then
  git push "$REMOTE" refs/heads/public-main:refs/heads/main
fi
