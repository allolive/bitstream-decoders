#!/bin/sh
# SPDX-License-Identifier: LGPL-3.0-or-later
#
# Build FFmpeg's AC-3 / E-AC-3 decoder as LGPL-only static libraries
# (libavcodec.a + libavutil.a + headers) for embedding into another library.
#
# Every setting can be given as an option or as the environment variable
# shown in brackets; options win.
#
#   --source PATH         FFmpeg release tarball            [FFMPEG_SOURCE]   (required)
#   --sha256 HEX          expected SHA-256 of the tarball   [FFMPEG_SHA256]   (required)
#   --prefix DIR          install prefix                    [PREFIX]          (required)
#   --build-dir DIR       scratch build directory           [BUILD_DIR]       (default: <prefix>.build)
#   --arch ARCH           target arch, e.g. x86_64, aarch64 [TARGET_ARCH]     (default: host)
#   --cpu CPU             FFmpeg --cpu value                [TARGET_CPU]
#   --cross-prefix P      toolchain prefix, e.g. aarch64-linux-gnu-  [CROSS_PREFIX]
#   --sysroot DIR         target sysroot                    [SYSROOT]
#   --cc CC               C compiler                        [CC]
#   --ar AR               archiver                          [AR]
#   --nm NM               symbol lister                     [NM]
#   --ranlib RANLIB       ranlib                            [RANLIB]
#   --extra-cflags FLAGS  extra C flags (e.g. -march/-mtune) [EXTRA_CFLAGS]
#   --jobs N              parallel make jobs                [JOBS]            (default: 4)
#
# Setting --cross-prefix, --sysroot or an --arch different from the host turns
# on FFmpeg's cross-compile mode with --target-os=linux.
#
# The script refuses to continue unless configure reports
# "License: LGPL version 2.1 or later": no GPL or version3 component may be
# enabled, so the result can be distributed under LGPL-2.1-or-later (and
# therefore embedded in an LGPL-3.0-or-later library).

set -eu

die() {
    echo "build.sh: error: $*" >&2
    exit 1
}

SOURCE=${FFMPEG_SOURCE:-}
SHA256=${FFMPEG_SHA256:-}
PREFIX_DIR=${PREFIX:-}
BUILD=${BUILD_DIR:-}
ARCH=${TARGET_ARCH:-}
CPU=${TARGET_CPU:-}
XPREFIX=${CROSS_PREFIX:-}
SYSROOT_DIR=${SYSROOT:-}
CC_BIN=${CC:-}
AR_BIN=${AR:-}
NM_BIN=${NM:-}
RANLIB_BIN=${RANLIB:-}
XCFLAGS=${EXTRA_CFLAGS:-}
NJOBS=${JOBS:-4}

need_arg() {
    [ $# -ge 2 ] || die "option $1 needs a value"
}

while [ $# -gt 0 ]; do
    case $1 in
        --source)        need_arg "$@"; SOURCE=$2; shift 2 ;;
        --sha256)        need_arg "$@"; SHA256=$2; shift 2 ;;
        --prefix)        need_arg "$@"; PREFIX_DIR=$2; shift 2 ;;
        --build-dir)     need_arg "$@"; BUILD=$2; shift 2 ;;
        --arch)          need_arg "$@"; ARCH=$2; shift 2 ;;
        --cpu)           need_arg "$@"; CPU=$2; shift 2 ;;
        --cross-prefix)  need_arg "$@"; XPREFIX=$2; shift 2 ;;
        --sysroot)       need_arg "$@"; SYSROOT_DIR=$2; shift 2 ;;
        --cc)            need_arg "$@"; CC_BIN=$2; shift 2 ;;
        --ar)            need_arg "$@"; AR_BIN=$2; shift 2 ;;
        --nm)            need_arg "$@"; NM_BIN=$2; shift 2 ;;
        --ranlib)        need_arg "$@"; RANLIB_BIN=$2; shift 2 ;;
        --extra-cflags)  need_arg "$@"; XCFLAGS=$2; shift 2 ;;
        --jobs)          need_arg "$@"; NJOBS=$2; shift 2 ;;
        -h|--help)       sed -n '2,30p' "$0"; exit 0 ;;
        *)               die "unknown option: $1" ;;
    esac
done

[ -n "$SOURCE" ] || die "no source tarball (--source / FFMPEG_SOURCE)"
[ -n "$SHA256" ] || die "no expected sha256 (--sha256 / FFMPEG_SHA256)"
[ -n "$PREFIX_DIR" ] || die "no install prefix (--prefix / PREFIX)"
[ -f "$SOURCE" ] || die "source tarball not found: $SOURCE"

# Absolute paths: configure and make run from the build directory.
abspath() {
    case $1 in
        /*) printf '%s\n' "$1" ;;
        *)  printf '%s/%s\n' "$(pwd)" "$1" ;;
    esac
}
SOURCE=$(abspath "$SOURCE")
PREFIX_DIR=$(abspath "$PREFIX_DIR")
[ -n "$BUILD" ] || BUILD=$PREFIX_DIR.build
BUILD=$(abspath "$BUILD")

# 1. Verify the tarball.
if command -v sha256sum >/dev/null 2>&1; then
    actual=$(sha256sum "$SOURCE" | cut -d' ' -f1)
elif command -v shasum >/dev/null 2>&1; then
    actual=$(shasum -a 256 "$SOURCE" | cut -d' ' -f1)
else
    die "neither sha256sum nor shasum is available"
fi
expected=$(printf '%s' "$SHA256" | tr 'A-F' 'a-f')
[ "$actual" = "$expected" ] || die "sha256 mismatch for $SOURCE: expected $expected, got $actual"
echo "build.sh: sha256 OK ($actual)"

# 2. Unpack into a fresh build directory.
rm -rf "$BUILD"
mkdir -p "$BUILD"
case $SOURCE in
    *.tar.xz)  xz -dc "$SOURCE" | tar -xf - -C "$BUILD" ;;
    *.tar.bz2) bzip2 -dc "$SOURCE" | tar -xf - -C "$BUILD" ;;
    *.tar.gz|*.tgz) gzip -dc "$SOURCE" | tar -xf - -C "$BUILD" ;;
    *) die "unsupported archive type: $SOURCE" ;;
esac
SRC_DIR=
for d in "$BUILD"/*; do
    if [ -x "$d/configure" ]; then
        SRC_DIR=$d
        break
    fi
done
[ -n "$SRC_DIR" ] || die "no configure script found in $SOURCE"

# 3. Configure. Only the AC-3 and E-AC-3 decoders and the AC-3 parser are
#    enabled; no external library is probed (--disable-autodetect), and
#    neither --enable-gpl nor --enable-version3 is passed.
HOST_ARCH=$(uname -m)
set -- \
    --prefix="$PREFIX_DIR" \
    --disable-everything \
    --disable-autodetect \
    --enable-decoder=ac3,eac3 \
    --enable-parser=ac3 \
    --disable-programs \
    --disable-doc \
    --disable-avformat \
    --disable-avdevice \
    --disable-swresample \
    --disable-swscale \
    --disable-avfilter \
    --disable-network \
    --enable-static \
    --disable-shared \
    --enable-pic \
    --enable-runtime-cpudetect \
    --disable-hardcoded-tables \
    --disable-debug \
    --enable-optimizations \
    --enable-asm

[ -n "$ARCH" ] && set -- "$@" --arch="$ARCH"
[ -n "$CPU" ] && set -- "$@" --cpu="$CPU"
if [ -n "$XPREFIX" ] || [ -n "$SYSROOT_DIR" ] || { [ -n "$ARCH" ] && [ "$ARCH" != "$HOST_ARCH" ]; }; then
    set -- "$@" --enable-cross-compile --target-os=linux
fi
[ -n "$XPREFIX" ] && set -- "$@" --cross-prefix="$XPREFIX"
[ -n "$SYSROOT_DIR" ] && set -- "$@" --sysroot="$SYSROOT_DIR"
[ -n "$CC_BIN" ] && set -- "$@" --cc="$CC_BIN"
[ -n "$AR_BIN" ] && set -- "$@" --ar="$AR_BIN"
[ -n "$NM_BIN" ] && set -- "$@" --nm="$NM_BIN"
[ -n "$RANLIB_BIN" ] && set -- "$@" --ranlib="$RANLIB_BIN"
# Every function and table in a section of its own, so that the linker of the library keeps
# only what the decoder reaches (sections change no instruction: the samples are the same).
XCFLAGS="${XCFLAGS:+$XCFLAGS }-ffunction-sections -fdata-sections"
set -- "$@" --extra-cflags="$XCFLAGS"
# (configure also passes --extra-cflags to the assembler on gas-syntax
# targets such as aarch64, so -march/-mcpu reach the .S files too.)

cd "$SRC_DIR"
echo "build.sh: configure $*"
./configure "$@" > "$BUILD/configure.out" 2>&1 || {
    tail -40 "$BUILD/configure.out" >&2
    [ -f ffbuild/config.log ] && tail -40 ffbuild/config.log >&2
    die "configure failed (log: $BUILD/configure.out)"
}
cat "$BUILD/configure.out"

license=$(grep '^License:' "$BUILD/configure.out" || true)
[ "$license" = "License: LGPL version 2.1 or later" ] ||
    die "configure did not select LGPL-2.1-or-later (got: '${license:-none}')"
grep -q '^CONFIG_GPL=yes' ffbuild/config.mak && die "CONFIG_GPL is enabled"
grep -q '^CONFIG_VERSION3=yes' ffbuild/config.mak && die "CONFIG_VERSION3 is enabled"
grep -q '^CONFIG_NONFREE=yes' ffbuild/config.mak && die "CONFIG_NONFREE is enabled"

# The configuration string FFmpeg keeps in its binary (avutil_configuration) and its data
# directory would carry this machine's paths: the build's own are put in their place by
# neutral ones, so no path of the machine that built it is in the result.
neutral() {
    [ -n "$2" ] || return 0
    sed -i "s#$2#$1#g" config.h
}
neutral /prefix "$PREFIX_DIR"
neutral /build "$BUILD"
neutral /source "$SRC_DIR"
neutral /sysroot "$SYSROOT_DIR"
[ -n "$XPREFIX" ] && case $XPREFIX in */*) neutral /toolchain "$(dirname "$XPREFIX")" ;; esac
for t in "$CC_BIN" "$AR_BIN" "$NM_BIN" "$RANLIB_BIN"; do
    case $t in */*) neutral /toolchain "$(dirname "$t")" ;; esac
done

# 4. Build and install.
make -j"$NJOBS"
rm -rf "$PREFIX_DIR"
make install

[ -f "$PREFIX_DIR/lib/libavcodec.a" ] || die "libavcodec.a was not installed"
[ -f "$PREFIX_DIR/lib/libavutil.a" ] || die "libavutil.a was not installed"
cp "$BUILD/configure.out" "$PREFIX_DIR/configure.out"
cp ffbuild/config.mak "$PREFIX_DIR/config.mak"
cp COPYING.LGPLv2.1 "$PREFIX_DIR/COPYING.LGPLv2.1"
echo "build.sh: $license"
echo "build.sh: installed into $PREFIX_DIR"
