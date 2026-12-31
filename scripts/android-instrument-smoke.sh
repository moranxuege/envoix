#!/usr/bin/env bash
set -euo pipefail

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo_root="$(cd "$script_dir/.." && pwd)"
android_dir="$repo_root/android"

if [[ "${ENVOIX_BUILD_LEASE_HELD:-0}" == "1" \
      && "${ENVOIX_BUILD_LEASE_MODE:-writer}" == "reader" \
      && "${ENVOIX_SKIP_BUILD:-0}" != "1" ]]; then
  echo "error: Android build cannot run under a reader lease" >&2
  exit 3
fi
if [[ "${ENVOIX_BUILD_LEASE_HELD:-0}" != "1" ]]; then
  if [[ "${ENVOIX_SKIP_BUILD:-0}" == "1" ]]; then
    exec "$repo_root/scripts/with-build-cache-guard.sh" \
      --preserve-build-products "$0" "$@"
  fi
  exec "$repo_root/scripts/with-build-cache-guard.sh" "$0" "$@"
fi

adb_bin="${ADB:-${ANDROID_HOME:-$HOME/Library/Android/sdk}/platform-tools/adb}"
main_apk="$android_dir/app/build/outputs/apk/debug/app-debug.apk"
test_apk="$android_dir/app/build/outputs/apk/androidTest/debug/app-debug-androidTest.apk"
default_tests="dev.envoix.app.TypedApplicationBindingInstrumentedTest"
default_tests+=",dev.envoix.app.RoomOutboxStoreInstrumentedTest"
default_tests+=",dev.envoix.app.ManifestSessionRecoveryInstrumentedTest"
default_tests+=",dev.envoix.app.DestinationReceiptInstrumentedTest"
default_tests+=",dev.envoix.app.RememberedPeerStoreInstrumentedTest"
default_tests+=",dev.envoix.app.NfcInvitationNdefInstrumentedTest"
test_class="${ENVOIX_ANDROID_TEST_CLASS:-$default_tests}"
test_runner="dev.envoix.app.test/androidx.test.runner.AndroidJUnitRunner"

if [[ ! -x "$adb_bin" ]]; then
  echo "error: adb not found at $adb_bin" >&2
  echo "set ADB=/path/to/adb or ANDROID_HOME=/path/to/sdk" >&2
  exit 2
fi

if [[ "${ENVOIX_SKIP_BUILD:-0}" != "1" ]]; then
  (
    cd "$android_dir"
    env \
      ANDROID_HOME="${ANDROID_HOME:-$HOME/Library/Android/sdk}" \
      ANDROID_SDK_ROOT="${ANDROID_SDK_ROOT:-${ANDROID_HOME:-$HOME/Library/Android/sdk}}" \
      ./gradlew :app:assembleDebug :app:assembleDebugAndroidTest --no-daemon
  )
fi

install_apk() {
  local apk="$1"
  local log_file
  log_file="$(mktemp "${TMPDIR:-/tmp}/envoix-adb-install.XXXXXX")"
  if ! "$adb_bin" install -r -t "$apk" 2>&1 | tee "$log_file"; then
    if grep -q "INSTALL_FAILED_USER_RESTRICTED" "$log_file"; then
      echo "error: Android blocked adb install with INSTALL_FAILED_USER_RESTRICTED." >&2
      echo "confirm the install prompt on the device, then rerun this script." >&2
      rm -f "$log_file"
      exit 3
    fi
    rm -f "$log_file"
    exit 1
  fi
  rm -f "$log_file"
}

install_apk "$main_apk"
install_apk "$test_apk"
"$adb_bin" shell am start -W -n dev.envoix.app/.MainActivity
"$adb_bin" shell pidof dev.envoix.app >/dev/null
instrument_log="$(mktemp "${TMPDIR:-/tmp}/envoix-android-instrument.XXXXXX")"
trap 'rm -f "$instrument_log"' EXIT
"$adb_bin" shell am instrument -w -e class "$test_class" "$test_runner" | tee "$instrument_log"
# adb can return success for an empty selection or a runner-side failure.
if grep -Eq 'FAILURES!!!|There (was|were) [0-9]+ failure|INSTRUMENTATION_FAILED|Process crashed' "$instrument_log" ||
    ! grep -Eq '^OK \([1-9][0-9]* tests?\)[[:space:]]*$' "$instrument_log"; then
  echo "error: Android instrumentation did not report a positive passing test count." >&2
  exit 1
fi

if [[ "${ENVOIX_TEST_CLEANUP:-0}" == "1" ]]; then
  "$adb_bin" uninstall dev.envoix.app.test >/dev/null || true
  "$adb_bin" uninstall dev.envoix.app >/dev/null || true
fi
