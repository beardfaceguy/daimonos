#!/usr/bin/env bash
#
# Build daimonos for this machine's CPU, install it, and re-pin Konzern to it.
#
#   scripts/install-native.sh
#
# Builds whatever this checkout holds, uncommitted changes included. The binary
# may crash on another CPU, so do not copy it to other machines. Linux only.
#
# Konzern refuses to run a harness whose checksum differs from its settings.
# This puts the new binary where Konzern's `[harness] binary` points, then runs
# `konzern harness pin`. Do not run it during a Konzern run or benchmark round.
#
# A replaced binary is kept beside the new one as `daimonos.previous`. After
# restoring one that Konzern uses, run `uv run konzern harness pin` in the
# Konzern checkout again.
#
# Environment:
#   KONZERN_DIR            Konzern checkout (default: `konzern` beside this
#                          repository; skipped when that has no konzern.toml)
#   DAIMONOS_INSTALL_PATH  where to install (default: /usr/local/bin/daimonos;
#                          asks for sudo when that folder is not writable)

set -euo pipefail

die() { echo "install-native: $*" >&2; exit 1; }

case "${1:-}" in
  "") ;;
  -h | --help) sed -n '3,/^$/s/^# \{0,1\}//p' "$0"; exit 0 ;;
  *) die "unknown argument: $1 (see --help)" ;;
esac

# Relative paths are the caller's, so resolve them before leaving its folder.
# -s keeps a symlink as named, so the link is replaced and not its target.
dest="$(realpath -ms -- "${DAIMONOS_INSTALL_PATH:-/usr/local/bin/daimonos}")"
konzern="${KONZERN_DIR:+$(realpath -m -- "$KONZERN_DIR")}"
cd "$(dirname "${BASH_SOURCE[0]}")/.."

# Settle everything about Konzern first: a long build should not end in a
# mistake that was visible at the start.
if [[ -n "$konzern" ]]; then
  [[ -f "$konzern/konzern.toml" ]] || die "KONZERN_DIR has no konzern.toml: $konzern"
else
  # The common git folder belongs to the main checkout, also in a worktree.
  konzern="$(realpath -m -- "$(git rev-parse --git-common-dir)/../../konzern")"
fi
harness=""
if [[ -f "$konzern/konzern.toml" ]]; then
  command -v uv >/dev/null || die "uv is needed to run konzern"
  harness="$(python3 - "$konzern" <<'PY'
import os, sys, tomllib
folder = sys.argv[1]
with open(os.path.join(folder, "konzern.toml"), "rb") as file:
    binary = tomllib.load(file).get("harness", {}).get("binary", "")
print(os.path.join(folder, binary) if binary else "")
PY
)"
  [[ -n "$harness" ]] || die "$konzern/konzern.toml has no [harness] binary"
fi

echo "Building $(git describe --always --dirty --all --long 2>/dev/null || echo 'this checkout') for this CPU"
# `daimonos --version` reports this commit. A checkout with a build.rs (#1764)
# works it out there, and refuses a supplied commit that ends in `-dirty`.
unset DAIMONOS_SOURCE_COMMIT
if [[ ! -e build.rs ]] && commit="$(git rev-parse --verify --quiet HEAD)"; then
  [[ -z "$(git status --porcelain --untracked-files=no)" ]] || commit+="-dirty"
  export DAIMONOS_SOURCE_COMMIT="$commit"
fi
built="target/native/release/daimonos"
# Cargo can be told to build into another folder. Undo that where possible, and
# never install an older build that was left in this one.
unset CARGO_BUILD_TARGET
rm -f "$built"
RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-C target-cpu=native" \
CARGO_PROFILE_RELEASE_LTO=fat \
CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1 \
  cargo build --release --locked --target-dir target/native
[[ -x "$built" ]] || die "cargo did not put the binary in $built; check your cargo settings"
"$built" --version

# Copy to a temporary name and rename, so that a running daimonos keeps its own
# file and nobody can start a half-written one.
place() {
  local to="$1" run=()
  [[ -w "$(dirname "$to")" ]] || run=(sudo)
  "${run[@]}" sh -c '
    set -e
    if [ -e "$2" ] && ! cmp -s "$1" "$2"; then cp -p "$2" "$2.previous"; fi
    install -m 755 "$1" "$2.new"
    mv -f "$2.new" "$2"
  ' sh "$built" "$to"
  echo "Installed $to"
}

place "$dest"

if [[ -z "$harness" ]]; then
  echo "No konzern.toml in $konzern, so there is no checksum to pin"
  exit 0
fi
[[ "$harness" -ef "$dest" ]] || place "$harness"
cd "$konzern"
uv run --frozen konzern --settings "$konzern/konzern.toml" harness pin || {
  code=$?
  echo "install-native: $harness is installed but not pinned, so Konzern will refuse to run it." >&2
  echo "Fix the problem above, then run \`uv run konzern harness pin\` in $konzern." >&2
  exit "$code"
}
