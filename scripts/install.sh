#!/bin/sh
# install.sh - install the single-file pony CLI on Linux (wave-p4 C-P4-4).
#
# Contract: .dev-team/contract-matrix-wave-p4-install-and-windows-update.md
#   (C-P4-4 + v2 section 5.2): POSIX sh, never consumes stdin, downloads the
#   release manifest + asset, strictly validates the manifest and asset name,
#   verifies byte size and sha256, then atomically installs `pony` only.
#
# Environment variables:
#   PONY_MANIFEST_URL      override the manifest URL (default: MinIO mirror, GitHub fallback)
#   PONY_INSTALL_DIR       install directory (default: $HOME/.local/bin)
#   PONY_INSTALL_PLATFORM  override detected platform (linux-x86_64 / linux-aarch64)
#
# Exit codes: 0 installed; 1 refused or failed (existing `pony` is never touched).
set -eu

DEFAULT_MANIFEST_URL="https://s3.ponyjob.top/pony-agent/pony-cli-latest.json"
FALLBACK_MANIFEST_URL="https://github.com/lanhui100/pony-agent/releases/latest/download/pony-cli-latest.json"

TMP_MANIFEST=""
TMP_ARTIFACT=""

cleanup() {
  if [ -n "${TMP_MANIFEST:-}" ]; then
    rm -f -- "$TMP_MANIFEST" 2>/dev/null || true
  fi
  if [ -n "${TMP_ARTIFACT:-}" ]; then
    rm -f -- "$TMP_ARTIFACT" 2>/dev/null || true
  fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

die() {
  printf 'error: %s\n' "$*" >&2
  exit 1
}

# ---- Platform detection (fail-closed: never guess an unsupported platform) ----
platform=""
if [ -n "${PONY_INSTALL_PLATFORM:-}" ]; then
  case "$PONY_INSTALL_PLATFORM" in
    linux-x86_64|linux-aarch64)
      platform="$PONY_INSTALL_PLATFORM"
      ;;
    *)
      die "unsupported platform '$PONY_INSTALL_PLATFORM': this installer supports linux-x86_64 and linux-aarch64 only (macOS is not released yet)"
      ;;
  esac
else
  os_name="$(uname -s 2>/dev/null || true)"
  arch_name="$(uname -m 2>/dev/null || true)"
  case "$os_name" in
    Linux)
      case "$arch_name" in
        x86_64|amd64) platform="linux-x86_64" ;;
        aarch64|arm64) platform="linux-aarch64" ;;
        *) die "unsupported Linux architecture '$arch_name' (supported: x86_64, aarch64)" ;;
      esac
      ;;
    Darwin)
      die "unsupported platform macOS: pony CLI for macOS is not released yet (supported: Linux x86_64 / aarch64)"
      ;;
    *)
      die "unsupported platform '$os_name': only Linux x86_64 / aarch64 are supported (macOS is not released yet)"
      ;;
  esac
fi

# ---- Manifest URL / install directory ----
manifest_url="${PONY_MANIFEST_URL:-}"
manifest_mode="any"
use_default_fallback=0
if [ -z "$manifest_url" ]; then
  manifest_url="$DEFAULT_MANIFEST_URL"
  manifest_mode="strict"
  use_default_fallback=1
fi
case "$manifest_url" in
  https://*) ;;
  file://*|http://*)
    if [ "$manifest_mode" = "strict" ]; then
      die "manifest URL must use https: $manifest_url"
    fi
    ;;
  *)
    die "unsupported manifest URL scheme: $manifest_url"
    ;;
esac
case "$manifest_url" in
  *://*)
    ;;
  *)
    die "invalid manifest URL (missing scheme separator //): $manifest_url"
    ;;
esac
case "$manifest_url" in
  */) die "invalid manifest URL (missing file name): $manifest_url" ;;
esac
manifest_dir="${manifest_url%/*}"
case "$manifest_dir" in
  https://[!/]*|http://[!/]*|file:///*)
    ;;
  *)
    die "invalid manifest URL (missing host or directory): $manifest_url"
    ;;
esac

install_dir="${PONY_INSTALL_DIR:-}"
if [ -z "$install_dir" ]; then
  home_dir="${HOME:-}"
  if [ -z "$home_dir" ]; then
    die "HOME is not set and PONY_INSTALL_DIR is empty"
  fi
  install_dir="$home_dir/.local/bin"
fi

fetch_url() { # <url> <dest> <strict|any>
  url="$1"
  dest="$2"
  mode="$3"
  if command -v curl >/dev/null 2>&1; then
    if [ "$mode" = "strict" ]; then
      curl -fsSL --proto '=https' --proto-redir '=https' --max-redirs 5 --max-time 300 -o "$dest" "$url"
    else
      curl -fsSL --max-redirs 5 --max-time 300 -o "$dest" "$url"
    fi
    return $?
  fi
  if [ "$mode" = "strict" ] && command -v wget >/dev/null 2>&1; then
    wget -q --https-only --max-redirect=5 --timeout=300 -O "$dest" "$url"
    return $?
  fi
  printf 'error: no supported downloader for %s (curl is required for custom manifest URLs; wget only for the default https URL)\n' "$url" >&2
  return 1
}

# ---- Download manifest to a temporary file inside the install directory ----
mkdir -p -- "$install_dir" || die "cannot create install directory: $install_dir"
TMP_MANIFEST="$(mktemp "$install_dir/.pony-manifest.XXXXXX")" || die "cannot create temporary file for manifest in $install_dir"
if ! fetch_url "$manifest_url" "$TMP_MANIFEST" "$manifest_mode"; then
  if [ "$use_default_fallback" -eq 1 ]; then
    manifest_url="$FALLBACK_MANIFEST_URL"
    manifest_dir="${manifest_url%/*}"
    fetch_url "$manifest_url" "$TMP_MANIFEST" "$manifest_mode" || die "failed to download manifest from mirror and fallback: $manifest_url"
  else
    die "failed to download manifest: $manifest_url"
  fi
fi

# ---- Strict manifest parsing (pure POSIX awk JSON subset; no eval) ----
# Input shape: build-cli-manifest.mjs pretty multi-line JSON.
# Output on success: version=..., asset=..., sha256=..., size=... (validated values only).
meta="$(awk -v platform="$platform" '
function fail(msg) {
  printf "error: invalid manifest: %s\n", msg > "/dev/stderr"
  exit 1
}
function decode_string(   out, ch, esc, hex) {
  pos++
  out = ""
  while (pos <= slen) {
    ch = substr(src, pos, 1)
    if (ch == "\"") { pos++; return out }
    if (ch == "\\") {
      pos++
      if (pos > slen) fail("unterminated escape in string")
      esc = substr(src, pos, 1)
      pos++
      if (esc == "\"") out = out "\""
      else if (esc == "\\") out = out "\\"
      else if (esc == "/") out = out "/"
      else if (esc == "b") out = out "\b"
      else if (esc == "f") out = out "\f"
      else if (esc == "n") out = out "\n"
      else if (esc == "r") out = out "\r"
      else if (esc == "t") out = out "\t"
      else if (esc == "u") {
        hex = substr(src, pos, 4)
        if (hex !~ /^[0-9A-Fa-f][0-9A-Fa-f][0-9A-Fa-f][0-9A-Fa-f]$/) fail("bad unicode escape")
        out = out "?"
        pos += 4
      } else fail("invalid escape sequence in string")
      continue
    }
    if (ch == "\n" || ch == "\r") fail("raw control character in string")
    out = out ch
    pos++
  }
  fail("unterminated string")
  return ""
}
function add_token(kind, val) {
  ntok++
  tkind[ntok] = kind
  tval[ntok] = val
}
function peek_kind() { return (tpos <= ntok) ? tkind[tpos] : "eof" }
function peek_val() { return (tpos <= ntok) ? tval[tpos] : "" }
function expect_punct(p) {
  if (peek_kind() != "punct" || peek_val() != p) fail("expected punctuation " p)
  tpos++
}
function expect_string(what) {
  if (peek_kind() != "str") fail("expected string for " what)
  v = peek_val()
  tpos++
  return v
}
function tokenize(   ch, start, num, c) {
  while (pos <= slen) {
    ch = substr(src, pos, 1)
    if (ch == " " || ch == "\t" || ch == "\n" || ch == "\r") { pos++; continue }
    if (ch == "\"") {
      add_token("str", decode_string())
      continue
    }
    if (ch == "{" || ch == "}" || ch == "[" || ch == "]" || ch == ":" || ch == ",") {
      add_token("punct", ch)
      pos++
      continue
    }
    if (ch == "-" || ch ~ /[0-9]/) {
      start = pos
      while (pos <= slen) {
        c = substr(src, pos, 1)
        if (c ~ /[0-9eE+.-]/) pos++
        else break
      }
      num = substr(src, start, pos - start)
      if (num !~ /^-?(0|[1-9][0-9]*)(\.[0-9]+)?([eE][+-]?[0-9]+)?$/) fail("invalid number token " num)
      add_token("num", num)
      continue
    }
    if (substr(src, pos, 4) == "true") { add_token("lit", "true"); pos += 4; continue }
    if (substr(src, pos, 5) == "false") { add_token("lit", "false"); pos += 5; continue }
    if (substr(src, pos, 4) == "null") { add_token("lit", "null"); pos += 4; continue }
    fail("unexpected character in manifest JSON")
  }
}
function parse_platform_entry(pname,   k, seen_asset, seen_sha, seen_size, asset_val, sha_val, size_val) {
  expect_punct("{")
  seen_asset = 0; seen_sha = 0; seen_size = 0
  asset_val = ""; sha_val = ""; size_val = ""
  if (peek_kind() == "punct" && peek_val() == "}") fail("empty platform object for " pname)
  while (1) {
    k = expect_string("platform entry key")
    expect_punct(":")
    if (k == "asset") {
      if (seen_asset) fail("duplicate asset for platform " pname)
      seen_asset = 1
      asset_val = expect_string("asset")
    } else if (k == "sha256") {
      if (seen_sha) fail("duplicate sha256 for platform " pname)
      seen_sha = 1
      sha_val = expect_string("sha256")
    } else if (k == "size") {
      if (seen_size) fail("duplicate size for platform " pname)
      seen_size = 1
      if (peek_kind() != "num") fail("size must be a number for platform " pname)
      size_val = peek_val()
      tpos++
    } else {
      fail("unexpected platform field " k " for platform " pname)
    }
    if (peek_kind() == "punct" && peek_val() == ",") { tpos++; continue }
    if (peek_kind() == "punct" && peek_val() == "}") { tpos++; break }
    fail("expected comma or closing brace in platform object " pname)
  }
  if (!seen_asset || !seen_sha || !seen_size) fail("missing asset/sha256/size for platform " pname)
  asset_of[pname] = asset_val
  sha_of[pname] = sha_val
  size_of[pname] = size_val
  platform_names[++platform_count] = pname
}
function parse_platforms(   pname) {
  expect_punct("{")
  if (peek_kind() == "punct" && peek_val() == "}") fail("platforms object is empty")
  while (1) {
    pname = expect_string("platform name")
    if (pname in asset_of) fail("duplicate platform key " pname)
    expect_punct(":")
    parse_platform_entry(pname)
    if (peek_kind() == "punct" && peek_val() == ",") { tpos++; continue }
    if (peek_kind() == "punct" && peek_val() == "}") { tpos++; break }
    fail("expected comma or closing brace in platforms object")
  }
}
function parse_manifest(   key, seen_schema, seen_surface, seen_version, seen_generated, seen_platforms) {
  expect_punct("{")
  seen_schema = 0; seen_surface = 0; seen_version = 0; seen_generated = 0; seen_platforms = 0
  schema_val = ""; surface_val = ""; version_val = ""
  if (peek_kind() == "punct" && peek_val() == "}") fail("manifest object is empty")
  while (1) {
    key = expect_string("top-level key")
    expect_punct(":")
    if (key == "schema") {
      if (seen_schema) fail("duplicate schema key")
      seen_schema = 1
      schema_val = expect_string("schema")
    } else if (key == "surface") {
      if (seen_surface) fail("duplicate surface key")
      seen_surface = 1
      surface_val = expect_string("surface")
    } else if (key == "version") {
      if (seen_version) fail("duplicate version key")
      seen_version = 1
      version_val = expect_string("version")
    } else if (key == "generated_at") {
      if (seen_generated) fail("duplicate generated_at key")
      seen_generated = 1
      expect_string("generated_at")
    } else if (key == "platforms") {
      if (seen_platforms) fail("duplicate platforms key")
      seen_platforms = 1
      parse_platforms()
    } else {
      fail("unexpected top-level key " key)
    }
    if (peek_kind() == "punct" && peek_val() == ",") { tpos++; continue }
    if (peek_kind() == "punct" && peek_val() == "}") { tpos++; break }
    fail("expected comma or closing brace in manifest object")
  }
  if (tpos <= ntok) fail("trailing content after manifest object")
  if (!seen_schema || !seen_version || !seen_platforms) fail("missing schema/version/platforms")
}
{ src = src $0 "\n" }
END {
  slen = length(src)
  pos = 1
  tpos = 1
  ntok = 0
  platform_count = 0
  tokenize()
  parse_manifest()
  if (schema_val != "pony-cli-manifest") fail("schema must be pony-cli-manifest")
  if (seen_surface && surface_val != "cli") fail("surface must be cli")
  if (version_val !~ /^[0-9]+\.[0-9]+\.[0-9]+$/) fail("version must be X.Y.Z")
  if (!(platform in asset_of)) fail("platform " platform " is missing from manifest platforms")
  for (i = 1; i <= platform_count; i++) {
    p = platform_names[i]
    expected = "pony-tui_" version_val "_" p
    if (p == "windows-x86_64") expected = expected ".exe"
    if (asset_of[p] != expected) fail("asset name mismatch for platform " p ": " asset_of[p])
    if (length(sha_of[p]) != 64 || tolower(sha_of[p]) !~ /^[0-9a-f]+$/) fail("sha256 must be 64 hex chars for platform " p)
    if (size_of[p] !~ /^[1-9][0-9]*$/ || length(size_of[p]) > 15) fail("size must be a positive decimal integer for platform " p)
  }
  printf "version=%s\nasset=%s\nsha256=%s\nsize=%s\n", version_val, asset_of[platform], tolower(sha_of[platform]), size_of[platform]
}
' "$TMP_MANIFEST")" || die "manifest validation failed: $manifest_url"

version="$(printf '%s\n' "$meta" | sed -n 's/^version=//p')"
asset="$(printf '%s\n' "$meta" | sed -n 's/^asset=//p')"
expected_sha="$(printf '%s\n' "$meta" | sed -n 's/^sha256=//p')"
expected_size="$(printf '%s\n' "$meta" | sed -n 's/^size=//p')"
if [ -z "$version" ] || [ -z "$asset" ] || [ -z "$expected_sha" ] || [ -z "$expected_size" ]; then
  die "manifest parse returned incomplete metadata"
fi

# Defense in depth: exact asset name for this platform and version only.
if [ "$asset" != "pony-tui_${version}_${platform}" ]; then
  die "refusing unexpected asset name: $asset"
fi

# ---- Download asset into a temporary file inside the install directory ----
TMP_ARTIFACT="$(mktemp "$install_dir/.pony-install.XXXXXX")" || die "cannot create temporary file in $install_dir"
asset_url="$manifest_dir/$asset"
fetch_url "$asset_url" "$TMP_ARTIFACT" "$manifest_mode" || die "failed to download asset: $asset_url"

# ---- Verify byte size and sha256 before touching the target ----
actual_size="$(wc -c < "$TMP_ARTIFACT" | tr -d '[:space:]')"
if [ "$actual_size" != "$expected_size" ]; then
  rm -f -- "$TMP_ARTIFACT"
  TMP_ARTIFACT=""
  die "size mismatch for $asset: expected $expected_size bytes, got $actual_size"
fi

sha_tool_hex() { # <file>
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{print $1}'
  elif command -v openssl >/dev/null 2>&1; then
    openssl dgst -sha256 "$1" | awk '{print $NF}'
  else
    return 1
  fi
}
if ! actual_sha="$(sha_tool_hex "$TMP_ARTIFACT")"; then
  rm -f -- "$TMP_ARTIFACT"
  TMP_ARTIFACT=""
  die "no sha256 tool available (need sha256sum, shasum or openssl)"
fi
actual_sha="$(printf '%s' "$actual_sha" | tr 'A-F' 'a-f')"
if [ "${#actual_sha}" -ne 64 ]; then
  rm -f -- "$TMP_ARTIFACT"
  TMP_ARTIFACT=""
  die "unexpected sha256 output length: ${#actual_sha}"
fi
case "$actual_sha" in
  *[!0-9a-f]*)
    rm -f -- "$TMP_ARTIFACT"
    TMP_ARTIFACT=""
    die "unexpected sha256 output value: $actual_sha"
    ;;
esac
if [ "$actual_sha" != "$expected_sha" ]; then
  rm -f -- "$TMP_ARTIFACT"
  TMP_ARTIFACT=""
  die "sha256 mismatch for $asset: expected $expected_sha, got $actual_sha"
fi

# ---- Atomic install (same-directory rename; never creates other binaries) ----
if ! chmod 755 -- "$TMP_ARTIFACT"; then
  rm -f -- "$TMP_ARTIFACT"
  TMP_ARTIFACT=""
  die "chmod failed on temporary file"
fi
if ! mv -f -- "$TMP_ARTIFACT" "$install_dir/pony"; then
  rm -f -- "$TMP_ARTIFACT"
  TMP_ARTIFACT=""
  die "failed to move binary into place: $install_dir/pony"
fi
TMP_ARTIFACT=""

printf 'Installed pony %s to %s\n' "$version" "$install_dir/pony"
case ":${PATH:-}:" in
  *":$install_dir:"*)
    ;;
  *)
    printf 'Note: %s is not on your PATH yet. Add it with: export PATH="%s:$PATH"\n' "$install_dir" "$install_dir"
    ;;
esac
