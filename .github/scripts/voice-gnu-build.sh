#!/usr/bin/env bash
# Builds Sonny's voice helper (sonny-voice) for Linux against glibc 2.28,
# as Codex ships a GNU voice host beside its static musl builds: ALSA,
# which the helper's audio goes through, is a shared library a static musl
# binary cannot load. Zig's clang links against glibc 2.28's symbols, so the
# helper runs on any Linux from Debian 10, Ubuntu 20.04, RHEL 8 and Amazon
# Linux 2023 on, with the system's own libasound.so.2.
#
# Needs zig and libasound2-dev, and ARCH set to x86_64 or aarch64 (the
# runner's own). Prints the helper's path.
set -euo pipefail

: "${ARCH:?ARCH environment variable is required}"
case "${ARCH}" in
  x86_64 | aarch64) ;;
  *)
    echo "Unexpected arch: ${ARCH}" >&2
    exit 1
    ;;
esac

target="${ARCH}-unknown-linux-gnu"
glibc="2.28"
tool_root="${RUNNER_TEMP:-/tmp}/voice-gnu-${ARCH}"
mkdir -p "${tool_root}"
cc="${tool_root}/zigcc"
cat >"${cc}" <<WRAPPER
#!/usr/bin/env bash
set -euo pipefail
args=()
skip_next=0
for arg in "\$@"; do
  if [[ "\${skip_next}" -eq 1 ]]; then
    skip_next=0
    continue
  fi
  case "\${arg}" in
    --target) skip_next=1; continue ;;
    --target=*|-target=*) continue ;;
    # rustc asks aarch64 links for the Cortex-A53 erratum fix, which zig's
    # linker front end refuses; the helper goes without it, as zig-built
    # programs do.
    -Wl,--fix-cortex-a53-843419|--fix-cortex-a53-843419) continue ;;
  esac
  args+=("\${arg}")
done
exec "$(command -v zig)" cc -target ${ARCH}-linux-gnu.${glibc} "\${args[@]}" -fno-sanitize=undefined
WRAPPER
chmod +x "${cc}"

upper="$(echo "${target}" | tr 'a-z-' 'A-Z_')"
lower="$(echo "${target}" | tr '-' '_')"
rustup target add "${target}" >&2
env "CC_${lower}=${cc}" "CARGO_TARGET_${upper}_LINKER=${cc}" PKG_CONFIG_ALLOW_CROSS=1 \
  cargo build --release --locked -p sonny-voice --bin sonny-voice --target "${target}" >&2

helper=".local/target/${target}/release/sonny-voice"
# No glibc symbol past the one it was built for.
newest="$(objdump -T "${helper}" | grep -o 'GLIBC_[0-9.]*' | sed 's/GLIBC_//' | sort -uV | tail -1)"
if [ "$(printf '%s\n%s\n' "${newest}" "${glibc}" | sort -V | tail -1)" != "${glibc}" ]; then
  echo "sonny-voice needs glibc ${newest}, past ${glibc}" >&2
  exit 1
fi
echo "${helper}"
