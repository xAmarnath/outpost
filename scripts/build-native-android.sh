#!/bin/sh
set -eu
project_root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
ndk=${1:-${ANDROID_HOME:-${ANDROID_SDK_ROOT:-}}/ndk/28.2.13676358}
case "$(uname -s)" in
  Linux) host=linux-x86_64 ;;
  Darwin) host=darwin-x86_64 ;;
  *) echo 'Unsupported NDK host' >&2; exit 1 ;;
esac
toolchain="$ndk/toolchains/llvm/prebuilt/$host/bin"
cd "$project_root"
for entry in 'aarch64-linux-android:aarch64-linux-android:arm64-v8a' 'armv7-linux-androideabi:armv7a-linux-androideabi:armeabi-v7a' 'x86_64-linux-android:x86_64-linux-android:x86_64' 'i686-linux-android:i686-linux-android:x86'; do
  target=${entry%%:*}; rest=${entry#*:}; clang=${rest%%:*}; abi=${rest#*:}
  linker_var=$(printf '%s' "$target" | tr '[:lower:]-' '[:upper:]_')
  cc_var=$(printf '%s' "$target" | tr '-' '_')
  env "CARGO_TARGET_${linker_var}_LINKER=$toolchain/${clang}26-clang" "CC_${cc_var}=$toolchain/${clang}26-clang" "AR_${cc_var}=$toolchain/llvm-ar" cargo build --locked --release -p outpost-native --target "$target"
  mkdir -p "app/build/rustJniLibs/$abi"
  cp "target/$target/release/liboutpost_native.so" "app/build/rustJniLibs/$abi/"
done
