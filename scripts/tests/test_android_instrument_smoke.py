from __future__ import annotations

import os
import re
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path


ROOT = Path(__file__).resolve().parents[2]


@unittest.skipIf(os.name == "nt", "Android smoke runner uses Bash")
class AndroidInstrumentSmokeTests(unittest.TestCase):
    def setUp(self) -> None:
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.directory = Path(temporary.name)
        scripts = self.directory / "scripts"
        scripts.mkdir()
        self.script = scripts / "android-instrument-smoke.sh"
        shutil.copy2(ROOT / "scripts" / self.script.name, self.script)
        # Only the copied runner is exercised. Both external commands are
        # fixtures, so the test never builds an APK or contacts an adb server.
        guard = scripts / "with-build-cache-guard.sh"
        guard.write_text(
            '#!/bin/bash\n[[ "$1" == --preserve-build-products ]] || exit 2\n'
            'shift\nENVOIX_BUILD_LEASE_HELD=1 ENVOIX_BUILD_LEASE_MODE=reader exec "$@"\n'
        )
        self.adb = scripts / "adb"
        self.adb.write_text(
            '#!/bin/bash\nprintf "%s\\n" "$*" >> "$TRACE"\n'
            'if [[ "$*" == "shell am instrument "* ]]; then echo "$REPORT"; fi\n'
        )
        for fixture in (self.script, self.adb, guard):
            fixture.chmod(0o700)
        self.trace = self.directory / "commands"

    def run_smoke(self, report: str, **settings: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [str(self.script)],
            env={
                "PATH": os.environ["PATH"],
                "HOME": str(self.directory),
                "TMPDIR": str(self.directory),
                "ADB": str(self.adb),
                "ENVOIX_SKIP_BUILD": "1",
                "TRACE": str(self.trace),
                "REPORT": report,
                **settings,
            },
            capture_output=True,
            text=True,
            timeout=10,
        )

    def test_default_suites_exist_and_no_device_settings_are_changed(self) -> None:
        result = self.run_smoke("OK (19 tests)")
        self.assertEqual(result.returncode, 0, result.stderr)
        commands = self.trace.read_text()
        for forbidden in ("settings put", "force-stop", "dismiss-keyguard", "pm grant", "stayon"):
            self.assertNotIn(forbidden, commands)
        selected = re.search(r"am instrument -w -e class (\S+)", commands)
        self.assertIsNotNone(selected)
        classes = selected.group(1).split(",")
        self.assertIn("dev.envoix.app.RememberedPeerStoreInstrumentedTest", classes)
        self.assertIn("dev.envoix.app.RoomOutboxStoreInstrumentedTest", classes)
        self.assertIn("dev.envoix.app.ManifestSessionRecoveryInstrumentedTest", classes)
        for name in classes:
            source = ROOT / "android/app/src/androidTest/java" / (name.replace(".", "/") + ".kt")
            self.assertIn("class " + name.split(".")[-1], source.read_text())

    def test_false_success_reports_are_rejected(self) -> None:
        for report in ("", "OK (0 tests)", "INSTRUMENTATION_FAILED", "FAILURES!!!\nOK (1 test)"):
            with self.subTest(report=report):
                self.assertNotEqual(self.run_smoke(report).returncode, 0)

    def test_one_selected_method_can_pass(self) -> None:
        selected = "dev.envoix.app.RoomOutboxStoreInstrumentedTest#sameManifestJobCannotBeQueuedForTwoRooms"
        result = self.run_smoke("OK (1 test)\r", ENVOIX_ANDROID_TEST_CLASS=selected)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("-e class " + selected, self.trace.read_text())


if __name__ == "__main__":
    unittest.main()
