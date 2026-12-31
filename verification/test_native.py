import faulthandler
import hashlib
import json
import os
import sys
import re
from pathlib import Path
import select
import shutil
import signal
import subprocess
import tempfile
import time
import unittest
import urllib.parse

from harness import DIST, SUFFIX, TARGET, WINDOWS, Machine, ReleaseServer, exchange, process_table, sha, wait_for
from test_no_installer_wording import runtime_offenders

def gate_pid(gate):
    """The pid a fixture gate recorded, once the file is complete."""
    try:
        return json.loads(gate.read_text())["pid"]
    except (OSError, ValueError, KeyError):
        return None


def process_alive(pid):
    if WINDOWS:
        listed = subprocess.run(["tasklist", "/FI", f"PID eq {pid}", "/NH"],
            capture_output=True, text=True).stdout
        return str(pid) in listed.split()
    # An exited orphan may stay a zombie until init reaps it: not alive.
    state = subprocess.run(["ps", "-o", "stat=", "-p", str(pid)],
        capture_output=True, text=True).stdout.strip()
    return bool(state) and not state.startswith("Z")


FAILURE_CODES = {
    "caller_not_computer", "candidate_check_failed", "candidate_check_timed_out",
    "candidate_start_failed", "disk_full", "downgrade_not_allowed", "download_failed", "download_stalled", "earlier_recovery_pending", "escape_failed",
    "install_failed", "installation_declined", "installation_dir_not_writable", "installation_held", "installation_path_mismatch",
    "interrupted_before_start", "legacy_failure", "operation_busy",
    "recovery_unresolved", "release_resolution_failed", "repair_not_needed",
    "request_conflict", "result_unreadable", "running_as_root", "unexpected_error",
}


# Matches the fake credential in verification/fixture.rs. Built at runtime so
# this file does not itself contain a token-shaped literal.
FAKE_GITHUB_TOKEN = "ghp_" + "abcdefghijklmnopqrstuvwxyz0123456789"


class InstallerContract(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.server = ReleaseServer()
        for version, behavior in (
            ("0.9.0", {"statusUnsupported": True, "stopBroken": True}),
            ("1.0.0", {}), ("1.1.0", {}), ("1.2.0", {"startFail": True}),
            ("1.3.0", {"reportedVersion": "9.9.9"}), ("1.4.0", {"stopBroken": True}),
            ("1.5.0", {"liveVersion": "9.9.9"}), ("1.6.0-fixture.1", {}),
            # Release candidates: Hands names them 1.7.0-rc.N, their bytes report 1.7.0.
            ("1.7.0-rc.1", {"reportedVersion": "1.7.0", "liveVersion": "1.7.0"}),
            ("1.7.0-rc.2", {"reportedVersion": "1.7.0", "liveVersion": "1.7.0"}),
            ("1.7.0-rc.3", {"reportedVersion": "1.7.0", "liveVersion": "1.7.0", "startFail": True}),
            ("1.7.0", {}),
        ):
            cls.server.publish(version, **behavior)

    @classmethod
    def tearDownClass(cls):
        cls.server.close()

    def setUp(self):
        faulthandler.dump_traceback_later(60, repeat=True)
        self.addCleanup(faulthandler.cancel_dump_traceback_later)
        self.server.requests.clear()
        self.server.request_times.clear()
        self.server.slow_checksums = 0.0
        self.server.channel_resolutions = 0
        self.server.mutable_redirect = False
        self.server.intercepted = False
        self.server.download_redirect = False
        self.server.refuse_installer_binary = False
        self.server.html_authority = False
        self.server.channels = {"main": "1.1.0", "alpha": "1.1.0", "fixture-channel": "1.6.0-fixture.1"}
        self.server.wrong_hash.clear()
        self.server.authority_lies.clear()
        self.server.authority_changes.clear()
        self.server.gzip_versions.clear()
        self.server.manifest_changes.clear()
        self.server.tamper_installer = False
        self.server.missing_checksums = False

    def machine(self):
        machine = self.server.machine()
        self.addCleanup(machine.close)
        return machine

    def assert_failure_contract(self, reply):
        self.assertNotEqual(reply["exitCode"], 0)
        self.assertIn(reply["code"], FAILURE_CODES)
        self.assertTrue(reply["reason"].strip())
        self.assertEqual(runtime_offenders(reply["reason"]), [])
        self.assertNotIn(reply["code"], reply["line"])
        if reply.get("diagnostic") is not None:
            self.assertTrue(reply["diagnostic"].strip())
            self.assertNotIn(reply["diagnostic"], reply["line"])
            self.assertNotIn(reply["diagnostic"], reply["reason"])
        if reply.get("receipt") is not None:
            receipt = reply["receipt"]
            self.assertEqual(receipt["code"], reply["code"])
            self.assertEqual(receipt["reason"], reply["reason"])
            self.assertEqual(runtime_offenders(receipt["reason"]), [])
            self.assertNotIn("reason", receipt["detail"])
            self.assertNotIn("error", receipt["detail"])
            self.assertNotIn("upgradeError", receipt["detail"])

    def test_published_matrix_main_execution_uses_single_updates_resolution(self):
        from unittest.mock import patch
        from matrix import execute, ROOT
        server = ReleaseServer()
        self.addCleanup(server.close)
        for version in ("1.0.0", "1.1.0"):
            server.publish(version)
        plan = {"schema": "installer-cold-matrix/v2", "installerCommit": subprocess.check_output(
                    ["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip(),
                "latest": "1.1.0", "excluded": ["fixture validates matrix execution, not published delivery"],
                "releases": {v: {"manifest": server.manifest(v)} for v in ("1.0.0", "1.1.0")},
                "cases": [{"kind": "upgrade", "source": "1.0.0", "target": "1.1.0", "selection": "main"}]}
        plan_path = server.root / "plan.json"
        output = server.root / "report.json"
        plan_path.write_text(json.dumps(plan))
        # Keep receipts available after execute() performs its normal cleanup.
        with patch('matrix.FrozenServer', return_value=server), patch.object(server, 'close'):
            self.assertEqual(execute(plan_path, output), 0)
            self.assertEqual(json.loads(output.read_text())["cases"][0]["status"], "PASS")

    def test_hands_gzip_and_wasm_install_from_one_frozen_release(self):
        self.server.gzip_versions.add("1.1.0")
        machine = self.machine()
        machine.json(["install", "--channel", "main"])
        self.assertEqual(sha(machine.binary.read_bytes()), sha(self.server.releases["1.1.0"]))
        requests = self.server.requests
        self.assertEqual(sum("/updates/check?" in p for p in requests), 1)
        selection = next(p for p in requests if "/updates/check?" in p)
        self.assertEqual(urllib.parse.parse_qs(urllib.parse.urlsplit(selection).query).get("current_version_code"), ["0"])
        self.assertTrue(any(p.endswith(TARGET + ".gz") for p in requests), requests)
        self.assertTrue(any(p.endswith("?kind=photon-wasm") for p in requests), requests)
        self.assertFalse(any("/computer/" in p or "manifest.json" in p for p in requests), requests)

    def test_incomplete_or_cross_identity_hands_response_is_rejected_before_download(self):
        mutations = {
            "missing wasm": lambda b: b["artifact"].pop("photon_wasm"),
            "wrong target": lambda b: b["artifact"].update(platform="other"),
            "other target URL": lambda b: b["artifact"].update(download_url=b["artifact"]["download_url"] + "-other"),
            "mutable URL": lambda b: b["artifact"].update(download_url=self.server.base + "/dl/raft-computer-cli/main/" + TARGET),
            "wrong wasm kind": lambda b: b["artifact"]["photon_wasm"].update(download_url=b["artifact"]["download_url"]),
            "other release": lambda b: b["release"].update(id="another-release"),
            "wrong version": lambda b: b["release"].update(version="1.0.0"),
        }
        for name, mutation in mutations.items():
            with self.subTest(name=name):
                self.server.authority_changes["1.1.0"] = mutation
                self.server.requests.clear()
                machine = self.machine()
                result = machine.run(["install", "--version", "1.1.0", "--json"])
                self.assertNotEqual(result.returncode, 0)
                self.assertFalse(machine.binary.exists())
                self.assertEqual(len(self.server.requests), 1, self.server.requests)

    def test_installed_cli_waiting_for_upgrade_is_not_a_running_service(self):
        machine = self.machine()
        machine.json(["install", "--version", "1.0.0"])
        self.assertIsNone(exchange(machine.home, "probe"))
        result = subprocess.run([str(machine.binary), "upgrade", "--version", "1.1.0", "--json"],
            env=machine.env({"RCI_FIXTURE_INSTALLER": str(self.server.installer),
                "RAFT_COMPUTER_INSTALLER_CALLER": "waiting-cli-v1"}),
            text=True, capture_output=True, timeout=180)
        self.assertEqual(result.returncode, 0, (result.stdout, result.stderr))
        self.assertEqual(json.loads(result.stdout)["receipt"]["outcome"], "promoted")
        self.assertEqual(machine.product(["--version"]).stdout.strip(), "1.1.0")
        self.assertIsNone(exchange(machine.home, "probe"))

    def test_waiting_cli_preserves_real_service_on_upgrade_and_rollback(self):
        for target, expected_exit, expected_outcome, expected_version in (
            ("1.1.0", 0, "promoted", "1.1.0"),
            ("1.2.0", 1, "rolled-back", "1.0.0"),
        ):
            with self.subTest(target=target):
                machine = self.machine()
                machine.json(["install", "--version", "1.0.0"])
                machine.product(["login"])
                machine.product(["start"])
                before = machine.live()
                parent = subprocess.Popen([str(machine.binary), "upgrade", "--version", target, "--json"],
                    env=machine.env({"RCI_FIXTURE_INSTALLER": str(self.server.installer),
                        "RAFT_COMPUTER_INSTALLER_CALLER": "waiting-cli-v1"}),
                    text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
                stdout, stderr = parent.communicate(timeout=120)
                self.assertEqual(parent.returncode, expected_exit, stdout + stderr)
                receipt = json.loads(stdout)["receipt"]
                self.assertEqual(receipt["outcome"], expected_outcome)
                if expected_outcome == "rolled-back":
                    reply = json.loads(stdout)
                    self.assert_failure_contract(reply)
                    self.assertEqual(
                        receipt["line"],
                        f"Raft Computer {target} didn't start correctly, so {expected_version} is still running. "
                        "Nothing else was changed. Run the same install command again to retry.",
                    )
                    self.assertEqual(
                        receipt["reason"],
                        f"Raft Computer {target} didn't start correctly, so {expected_version} is still running.",
                    )
                    self.assertEqual(receipt["code"], "candidate_start_failed")
                record = json.loads((machine.state / "product-state.json").read_text())
                self.assertEqual([p["pid"] for p in record["initialProcesses"]], [before["pid"]])
                self.assertNotIn(parent.pid, record["forcedStops"])
                self.assertEqual(machine.live()["version"], expected_version)
                self.assertNotEqual(machine.live()["pid"], before["pid"])

    def test_failed_candidate_start_preserves_private_bounded_diagnostic(self):
        self.server.publish("1.0.38")
        self.server.publish("1.0.39", startDiagnostic=True)
        machine = self.machine()
        machine.json(["install", "--version", "1.0.38"])
        machine.login_start()
        diagnostics = machine.state / "diagnostics"
        diagnostics.mkdir()
        for index in range(20):
            (diagnostics / f"00000000-0000-4000-8000-{index:012d}.json").write_text(
                json.dumps(
                    {
                        "formatVersion": 1,
                        "operationId": f"older-{index}",
                        "slot": "experiment",
                        "version": "1.0.39",
                        "action": "start",
                        "argv": ["start"],
                        "failure": "nonzero-exit",
                        "exitCode": 1,
                        "stderrTail": "older failure",
                        "stderrTruncated": False,
                        "recordedAtMs": index,
                    }
                )
            )

        result = machine.run(
            ["upgrade", "--version", "1.0.39", "--json"],
            extra={"RAFT_COMPUTER_OPERATION_ID": "diagnostic-upgrade"},
        )
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertNotIn("short-password", result.stdout + result.stderr)
        self.assertNotIn("json-short-value", result.stdout + result.stderr)
        self.assertNotIn("basic-short-value", result.stdout + result.stderr)
        self.assertNotIn("compact-secret", result.stdout + result.stderr)
        self.assertNotIn("fixture-token", result.stdout + result.stderr)
        self.assertNotIn("spaced-password", result.stdout + result.stderr)
        self.assertNotIn("spaced-token", result.stdout + result.stderr)
        self.assertNotIn("cookie-secret", result.stdout + result.stderr)
        self.assertNotIn("pw123", result.stdout + result.stderr)
        self.assertNotIn(FAKE_GITHUB_TOKEN, result.stdout + result.stderr)
        self.assertNotIn("glpat-shortTok", result.stdout + result.stderr)
        self.assertNotIn("multiline-short-value", result.stdout + result.stderr)
        receipt = json.loads(result.stdout)["receipt"]
        self.assertEqual(receipt["outcome"], "rolled-back")
        self.assert_failure_contract(json.loads(result.stdout))
        reference = receipt["detail"]["startFailureDiagnostic"]
        self.assertRegex(reference, r"^diagnostics/[0-9a-f-]+\.json$")
        self.assertEqual(
            receipt["detail"]["diagnostic"],
            "experiment probe failed: HOST_COMMAND_FAILED: probe (exit 1): "
            f"candidate was not started successfully; private diagnostic {reference}",
        )

        diagnostic_path = machine.state / reference
        self.assertEqual(len(list(diagnostics.glob("*.json"))), 16)
        diagnostic = json.loads(diagnostic_path.read_text())
        self.assertEqual(diagnostic["formatVersion"], 1)
        self.assertEqual(diagnostic["operationId"], "diagnostic-upgrade")
        self.assertEqual(diagnostic["slot"], "experiment")
        self.assertEqual(diagnostic["version"], "1.0.39")
        self.assertEqual(diagnostic["action"], "start")
        self.assertEqual(diagnostic["argv"], ["start"])
        self.assertEqual(diagnostic["failure"], "nonzero-exit")
        self.assertEqual(diagnostic["exitCode"], 23)
        self.assertTrue(diagnostic["stderrTruncated"])
        self.assertLessEqual(len(diagnostic["stderrTail"].encode()), 2048)
        self.assertFalse(any(ord(char) < 32 or ord(char) == 127 for char in diagnostic["stderrTail"]))
        self.assertNotIn("short-password", diagnostic["stderrTail"])
        self.assertNotIn("json-short-value", diagnostic["stderrTail"])
        self.assertNotIn("basic-short-value", diagnostic["stderrTail"])
        self.assertNotIn("fixture-token", diagnostic["stderrTail"])
        self.assertNotIn("compact-secret", diagnostic["stderrTail"])
        self.assertNotIn("spaced-password", diagnostic["stderrTail"])
        self.assertNotIn("spaced-token", diagnostic["stderrTail"])
        self.assertNotIn("cookie-secret", diagnostic["stderrTail"])
        self.assertNotIn("pw123", diagnostic["stderrTail"])
        self.assertNotIn(FAKE_GITHUB_TOKEN, diagnostic["stderrTail"])
        self.assertNotIn("glpat-shortTok", diagnostic["stderrTail"])
        self.assertNotIn("multiline-short-value", diagnostic["stderrTail"])
        self.assertIn("<redacted>", diagnostic["stderrTail"])
        self.assertIn("harmless candidate context remains available", diagnostic["stderrTail"])
        if not WINDOWS:
            self.assertEqual(diagnostic_path.stat().st_mode & 0o777, 0o600)
        self.assertEqual(machine.live()["version"], "1.0.38")

    def test_candidate_that_connects_late_is_promoted(self):
        self.server.publish("1.0.38")
        self.server.publish("1.0.39", startDisconnected=2)
        machine = self.machine()
        machine.json(["install", "--version", "1.0.38"])
        machine.login_start()

        result = machine.run(["upgrade", "--version", "1.0.39", "--json"])
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        receipt = json.loads(result.stdout)["receipt"]
        self.assertEqual(receipt["outcome"], "promoted")
        self.assertNotIn("startFailureDiagnostic", receipt["detail"])
        self.assertEqual((machine.home / "fixture-disconnected-starts").read_text(), "...")
        self.assertEqual(machine.live()["version"], "1.0.39")

    def test_unwritable_diagnostic_surface_does_not_block_rollback(self):
        self.server.publish("1.0.38")
        self.server.publish("1.0.39", startDiagnostic=True)
        machine = self.machine()
        machine.json(["install", "--version", "1.0.38"])
        machine.login_start()
        (machine.state / "diagnostics").write_bytes(b"not a directory")

        result = machine.run(
            ["upgrade", "--version", "1.0.39", "--json"],
            extra={"RAFT_COMPUTER_OPERATION_ID": "diagnostic-write-failure"},
        )
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        receipt = json.loads(result.stdout)["receipt"]
        self.assertEqual(receipt["outcome"], "rolled-back")
        self.assertNotIn("startFailureDiagnostic", receipt["detail"])
        self.assertEqual(machine.live()["version"], "1.0.38")

    def assert_remote_service_parent_is_still_stopped_and_replaced(self):
        machine = self.server.machine()
        try:
            machine.json(["install", "--version", "1.0.0"])
            machine.product(["login"])
            start = subprocess.run([str(machine.binary), "start"],
                env=machine.env({"RCI_FIXTURE_INSTALLER": str(self.server.installer)}),
                text=True, capture_output=True, timeout=20)
            self.assertEqual(start.returncode, 0, start.stderr)
            before = machine.live()
            self.assertIsNotNone(before)
            exchange(machine.home, "upgrade")
            receipt_path = machine.state / "receipts" / (sha(b"remote-caller-regression") + ".json")
            wait_for(lambda: receipt_path.exists(), timeout=90)
            # A durable receipt precedes worker cleanup and launcher exit. Reap the
            # exact detached instance before teardown can delete its state home.
            settled = subprocess.run([str(machine.binary), "__wait-remote-installer"],
                env=machine.env(), text=True, capture_output=True, timeout=70)
            self.assertEqual(settled.returncode, 0, settled.stdout + settled.stderr)
            receipt = json.loads(receipt_path.read_text())
            self.assertEqual(receipt["outcome"], "promoted", receipt)
            record = json.loads((machine.state / "product-state.json").read_text())
            self.assertIsNone(record["waitingCaller"])
            self.assertIn(before["pid"], [p["pid"] for p in record["initialProcesses"]])
            self.assertNotEqual(machine.live()["pid"], before["pid"])
            self.assertEqual(machine.live()["version"], "1.1.0")
        finally:
            machine.close()
            self.server.machines.remove(machine)

    def test_remote_service_parent_is_still_stopped_and_replaced(self):
        self.assert_remote_service_parent_is_still_stopped_and_replaced()

    @unittest.skipUnless(TARGET == "darwin-x64", "macOS x64 caller-exit stress")
    def test_remote_service_parent_exit_converges_ten_times_on_macos_x64(self):
        for iteration in range(10):
            with self.subTest(iteration=iteration):
                self.assert_remote_service_parent_is_still_stopped_and_replaced()

    def test_upgrade_started_inside_the_computer_is_refused_before_stopping(self):
        self._assert_upgrade_inside_the_computer_is_refused("agent-upgrade")

    def test_leaked_remote_label_does_not_skip_the_inside_computer_refusal(self):
        # A web upgrade's id and `remote:` label used to leak into the service
        # and every agent (#proj-raft-computer:#32); the refusal is decided
        # from the process tree, so the label must not exempt the agent.
        self._assert_upgrade_inside_the_computer_is_refused("agent-upgrade-leaked")

    def test_the_started_computer_inherits_no_installer_run_variables(self):
        machine = self.machine()
        machine.json(["install", "--version", "1.0.0"])
        machine.login_start()
        # A `remote:` label is honored only from the service itself (refused
        # from this test's shell), so a caller-supplied approver stands in.
        leaked = {"RAFT_COMPUTER_OPERATION_ID": "web-upgrade", "RAFT_COMPUTER_APPROVED_BY": "a script",
            "RAFT_COMPUTER_NON_INTERACTIVE": "1"}
        upgraded = machine.json(["upgrade", "--version", "1.1.0"], extra=leaked)
        self.assertIn("It is running.", upgraded["line"])
        self.assertEqual(machine.live()["version"], "1.1.0")
        self.assertEqual(json.loads((machine.home / "fixture-service-env.json").read_text()), [])

    def test_an_agent_calling_the_installer_directly_is_refused_before_stopping(self):
        # Not through the CLI: the installer's parent is the agent's shell, so
        # the refusal has to look further up the tree (#proj-raft-computer:#32).
        if WINDOWS:
            self.skipTest("the fixture agent shell is POSIX sh")
        self._assert_upgrade_inside_the_computer_is_refused("agent-installer-direct")

    def test_an_agent_calling_the_installer_directly_with_a_leaked_remote_label_is_refused(self):
        if WINDOWS:
            self.skipTest("the fixture agent shell is POSIX sh")
        self._assert_upgrade_inside_the_computer_is_refused("agent-installer-direct-leaked")

    def test_a_leaked_remote_label_outside_the_computer_is_refused_with_the_variables_to_drop(self):
        # A user's own shell that picked up a finished web upgrade's variables
        # (Carl on xxwork): not a web upgrade, so refused, and told what to unset.
        machine = self.machine()
        machine.json(["install", "--version", "1.0.0"])
        self.server.requests.clear()
        held = machine.json(["upgrade", "--version", "1.1.0"], expected=2, extra={
            "RAFT_COMPUTER_OPERATION_ID": "finished-web-upgrade",
            "RAFT_COMPUTER_APPROVED_BY": "remote:finished-web-upgrade"})
        self.assertEqual(held["code"], "installation_held", held)
        self.assertIn("env -u RAFT_COMPUTER_OPERATION_ID -u RAFT_COMPUTER_APPROVED_BY", held["line"])
        self.assertEqual(machine.self_version(), "1.0.0")
        self.assertEqual(self.server.requests, [])
        self.assertFalse((machine.state / "receipts" / (sha(b"finished-web-upgrade") + ".json")).exists())
        # Without them the same command upgrades; an operation id alone is
        # only an id (replay), not an approval.
        upgraded = machine.json(["upgrade", "--version", "1.1.0"], extra={"RAFT_COMPUTER_OPERATION_ID": "my-own-id"})
        self.assertEqual(upgraded["receipt"]["outcome"], "promoted", upgraded)

    def _assert_upgrade_inside_the_computer_is_refused(self, action):
        machine = self.server.machine()
        try:
            machine.json(["install", "--version", "1.0.0"])
            machine.product(["login"])
            start = subprocess.run([str(machine.binary), "start"],
                env=machine.env({"RCI_FIXTURE_INSTALLER": str(self.server.installer)}),
                text=True, capture_output=True, timeout=20)
            self.assertEqual(start.returncode, 0, start.stderr)
            before = machine.live()
            self.assertIsNotNone(before)
            self.server.requests.clear()
            exchange(machine.home, action)
            exit_path = machine.home / "fixture-agent-upgrade.exit"
            wait_for(lambda: exit_path.exists(), timeout=60)
            self.assertEqual(exit_path.read_text(), "2")
            reply = json.loads((machine.home / "fixture-agent-upgrade.out").read_text())
            self.assertEqual(reply["code"], "installation_held", reply)
            self.assertIn("started from inside Raft Computer", reply["line"])
            self.assertEqual(runtime_offenders(reply["line"]), [])
            # Nothing was touched: same service instance, same version, no
            # operation started and nothing downloaded.
            self.assertEqual(machine.live(), before)
            self.assertEqual(machine.self_version(), "1.0.0")
            self.assertFalse((machine.state / "active.json").exists())
            self.assertEqual(self.server.requests, [])
            # Not a web upgrade's run: a leaked id's request is never
            # settled from here (it has its own result, or its run is still
            # working on it).
            self.assertFalse((machine.state / "receipts" / (sha(b"finished-web-upgrade") + ".json")).exists())
        finally:
            machine.close()
            self.server.machines.remove(machine)

    def web_service(self):
        """An installed, running Computer that can start web upgrades."""
        machine = self.machine()
        machine.json(["install", "--version", "1.0.0"])
        machine.product(["login"])
        start = subprocess.run([str(machine.binary), "start"],
            env=machine.env({"RCI_FIXTURE_INSTALLER": str(self.server.installer)}),
            text=True, capture_output=True, timeout=20)
        self.assertEqual(start.returncode, 0, start.stderr)
        self.assertIsNotNone(wait_for(machine.live))
        return machine

    def web_upgrade(self, machine, request_id, action="upgrade", **fields):
        """Starts a web upgrade the way the service does, waits for its run to
        exit, and returns its receipt (None when it left none)."""
        identity = machine.home / "fixture-remote-installer.json"
        identity.unlink(missing_ok=True)
        path = machine.state / "receipts" / (sha(request_id.encode()) + ".json")
        exchange(machine.home, action, id=request_id, **fields)
        wait_for(identity.exists, timeout=30)
        settled = subprocess.run([str(machine.binary), "__wait-remote-installer"],
            env=machine.env(), text=True, capture_output=True, timeout=70)
        self.assertEqual(settled.returncode, 0, settled.stdout + settled.stderr)
        if not path.exists():
            return None
        receipt = json.loads(path.read_text())
        self.assertEqual(receipt["protocol"], "raft-computer-installer/v3")
        self.assertEqual(receipt["id"], request_id)
        self.assertEqual(receipt["operation"], "upgrade")
        self.assertEqual(receipt["approvedBy"], "remote:" + request_id)
        self.assertEqual(receipt["targetVersion"], "1.1.0")
        self.assertEqual(runtime_offenders(receipt["line"]), [])
        if receipt["exitCode"] != 0:
            self.assertIn(receipt["code"], FAILURE_CODES)
            self.assertEqual(runtime_offenders(receipt["reason"]), [])
            self.assertNotIn(receipt["code"], receipt["line"])
        return receipt

    def assert_untouched(self, machine, before):
        self.assertEqual(machine.live(), before)
        self.assertEqual(machine.self_version(), "1.0.0")
        self.assertFalse((machine.state / "active.json").exists())

    def test_a_web_upgrade_refused_inside_another_computer_leaves_a_receipt(self):
        # The service that starts it runs below another Computer: refused,
        # and the web upgrade waiting for the answer gets it as its receipt
        # instead of waiting out its deadline.
        machine = self.web_service()
        before = machine.live()
        receipt = self.web_upgrade(machine, "nested-web", "nested-web-upgrade")
        self.assertEqual(receipt["outcome"], "held")
        self.assertEqual(receipt["exitCode"], 2)
        self.assertEqual(receipt["code"], "installation_held")
        self.assertEqual(receipt["reason"], "The upgrade was started from inside Raft Computer.")
        self.assertIn("is an ancestor", receipt["detail"]["diagnostic"])
        self.assert_untouched(machine, before)

    def test_an_early_refusal_never_settles_an_id_something_was_started_for(self):
        # The same shape as a CLI from before the caller declaration run by
        # an agent with a leaked id: that id's own run may still be working
        # (it saved its plan before it started the service that leaked it).
        machine = self.web_service()
        before = machine.live()
        started = machine.state / "operations" / sha(b"in-flight-web")
        started.mkdir(parents=True)
        self.assertIsNone(self.web_upgrade(machine, "in-flight-web", "nested-web-upgrade"))
        self.assert_untouched(machine, before)

    @unittest.skipIf(WINDOWS or os.geteuid() == 0, "Unix permissions; root bypasses them")
    def test_a_web_upgrade_refused_up_front_leaves_a_receipt_and_never_replaces_one(self):
        machine = self.web_service()
        before = machine.live()
        claims = machine.state / "gate" / "upgrade.lock.claims"
        claims.chmod(0o555)
        self.addCleanup(claims.chmod, 0o755)
        receipt = self.web_upgrade(machine, "unwritable-web")
        self.assertEqual(receipt["outcome"], "failed")
        self.assertEqual(receipt["exitCode"], 1)
        self.assertEqual(receipt["code"], "installation_dir_not_writable")
        self.assertIn("permission denied", receipt["reason"])
        self.assertIn("chmod -R u+w ~/computer", receipt["nextStep"])
        # Create-only: an id that already has a result keeps it, whatever
        # this run would have said.
        path = machine.state / "receipts" / (sha(b"finished-web") + ".json")
        finished = dict(receipt, id="finished-web", approvedBy="remote:finished-web", outcome="promoted",
            exitCode=0, line="Upgraded to 1.1.0.", nextStep=None, detail={})
        del finished["reason"], finished["code"]
        path.write_text(json.dumps(finished))
        written = path.read_bytes()
        self.assertEqual(self.web_upgrade(machine, "finished-web")["outcome"], "promoted")
        self.assertEqual(path.read_bytes(), written)
        self.assert_untouched(machine, before)

    def test_a_web_upgrade_that_fails_with_an_error_leaves_a_receipt(self):
        # An error that reached main() used to leave only a private
        # diagnostic record.
        if WINDOWS:
            self.skipTest("a directory in place of a file fails differently on Windows")
        machine = self.web_service()
        before = machine.live()
        durable = machine.state / "bin" / "raft-computer-installer"
        durable.unlink()
        durable.mkdir()
        receipt = self.web_upgrade(machine, "error-web")
        self.assertEqual(receipt["outcome"], "failed")
        self.assertEqual(receipt["code"], "unexpected_error")
        self.assertEqual(receipt["reason"], "The installation could not finish.")
        self.assertTrue(receipt["detail"]["diagnostic"].strip())
        self.assertEqual(len(list((machine.state / "diagnostics").glob("cli-*.json"))), 1)
        self.assert_untouched(machine, before)

    def test_a_web_upgrade_refused_while_another_runs_leaves_a_receipt(self):
        machine = self.web_service()
        gate = machine.home / "stop-gate.json"
        local = subprocess.Popen([str(self.server.installer), "upgrade", "--version", "1.1.0", "--json"],
            env=machine.env({"RCI_FIXTURE_STOP_GATE": str(gate)}),
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        try:
            wait_for(gate.exists, timeout=90)
            receipt = self.web_upgrade(machine, "busy-web")
            self.assertEqual(receipt["outcome"], "held")
            self.assertEqual(receipt["code"], "operation_busy")
            self.assertEqual(receipt["reason"], "Another installation is running on this machine.")
        finally:
            gate.with_suffix(".release").touch()
            stdout, stderr = local.communicate(timeout=150)
        self.assertEqual(local.returncode, 0, stdout + stderr)
        self.assertEqual(json.loads(stdout)["receipt"]["outcome"], "promoted")

    def test_old_noninteractive_cli_is_rejected_without_stopping_it(self):
        machine = self.machine()
        machine.json(["install", "--version", "1.0.0"])
        before = machine.binary.read_bytes()
        self.server.requests.clear()
        result = subprocess.run([str(machine.binary), "upgrade", "--version", "1.1.0"],
            env=machine.env({"RCI_FIXTURE_INSTALLER": str(self.server.installer)}),
            text=True, capture_output=True, timeout=30)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("This command is started by Raft Computer", result.stderr)
        self.assertEqual(runtime_offenders(result.stdout + result.stderr), [])
        self.assertEqual(machine.binary.read_bytes(), before)
        self.assertEqual(self.server.requests, [])
        self.assertFalse((machine.state / "active.json").exists())

    def test_waiting_marker_from_non_product_parent_is_rejected(self):
        machine = self.machine()
        machine.json(["install", "--version", "1.0.0"])
        result = machine.run(["upgrade"], extra={"RAFT_COMPUTER_INSTALLER_CALLER": "waiting-cli-v1"})
        self.assertEqual(result.returncode, 1)
        self.assertIn(
            "The installation could not finish. Run the same install command again.",
            result.stderr,
        )
        self.assertNotIn("installed immediate parent", result.stderr)
        self.assertEqual(runtime_offenders(result.stdout + result.stderr), [])
        self.assertEqual(machine.self_version(), "1.0.0")

    @unittest.skipIf(WINDOWS, "terminal rejection case uses Unix PTY; Windows also tests noninteractive rejection")
    def test_terminal_does_not_substitute_for_waiting_declaration(self):
        import pty
        machine = self.machine()
        machine.json(["install", "--version", "1.0.0"])
        environment = machine.env({"CI": "", "RAFT_COMPUTER_NON_INTERACTIVE": "0",
            "RCI_FIXTURE_INSTALLER": str(self.server.installer)})
        command = [str(machine.binary), "upgrade", "--version", "1.1.0", "--yes", "--json"]
        pid, terminal = pty.fork()
        if pid == 0:
            os.execve(command[0], command, environment)
        captured = bytearray()
        deadline = time.monotonic() + 120
        try:
            while time.monotonic() < deadline:
                if select.select([terminal], [], [], 0.1)[0]:
                    try:
                        data = os.read(terminal, 8192)
                    except OSError:
                        break
                    if not data:
                        break
                    captured.extend(data)
            else:
                os.kill(pid, signal.SIGKILL)
                self.fail("undeclared CLI rejection timed out")
            _, status = os.waitpid(pid, 0)
            self.assertEqual(os.waitstatus_to_exitcode(status), 1, captured.decode(errors="replace"))
            rendered = captured.decode(errors="replace")
            reply = json.loads(rendered.strip())
            self.assert_failure_contract(reply)
            self.assertEqual(reply["code"], "caller_not_computer")
            self.assertIsNone(reply["receipt"])
            self.assertIn("This command is started by Raft Computer", reply["line"])
            self.assertEqual(runtime_offenders(reply["line"] + reply["reason"]), [])
        finally:
            os.close(terminal)
        self.assertEqual(machine.self_version(), "1.0.0")
        self.assertIsNone(machine.live())
        self.assertFalse((machine.state / "active.json").exists())

    def test_human_failure_output_hides_internal_failure_concepts(self):
        rollback = self.machine()
        rollback.json(["install", "--version", "1.0.0"])
        rollback.login_start()
        result = rollback.run(["upgrade", "--version", "1.2.0"])
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn(
            "Raft Computer 1.2.0 didn't start correctly, so 1.0.0 is still running. Nothing else was changed. Run the same install command again to retry.",
            result.stdout,
        )
        self.assertEqual(runtime_offenders(result.stdout + result.stderr), [])

        unresolved = self.machine()
        unresolved.json(["install", "--version", "1.0.0"])
        unresolved.login_start()
        (unresolved.k / "operation.json").write_text("broken")
        result = unresolved.run(["repair", "--version", "1.2.0"])
        self.assertEqual(result.returncode, 3, result.stdout + result.stderr)
        self.assertIn(
            "Raft Computer's current status couldn't be confirmed. Run the same command again to continue.",
            result.stdout,
        )
        self.assertEqual(runtime_offenders(result.stdout + result.stderr), [])

        rejected = self.machine()
        rejected.json(["install", "--version", "1.0.0"])
        result = subprocess.run(
            [str(rejected.binary), "upgrade", "--version", "1.1.0"],
            env=rejected.env({"RCI_FIXTURE_INSTALLER": str(self.server.installer)}),
            text=True,
            capture_output=True,
            timeout=30,
        )
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("This command is started by Raft Computer", result.stderr)
        self.assertEqual(runtime_offenders(result.stdout + result.stderr), [])

    def test_short_lived_protocol_replies_are_flushed(self):
        machine = self.machine()
        for _ in range(20):
            # These tiny responses race process::exit unless the same stdout
            # instance is flushed before the worker/controller exits.
            reply = machine.json(["status"])
            self.assertEqual(reply["exitCode"], 0)
            controller = subprocess.run([str(self.server.installer), "--host-controller"],
                input=json.dumps({"protocolVersion": 1, "action": "fence"}),
                env=machine.env(), text=True, capture_output=True, timeout=20)
            self.assertEqual(controller.returncode, 0, controller.stderr)
            self.assertEqual(json.loads(controller.stdout), {"protocolVersion": 1, "ok": True})

    def test_controller_keeps_missing_transaction_state_uncertain(self):
        machine = self.machine()
        response = subprocess.run([str(self.server.installer), "--host-controller"],
            input=json.dumps({"protocolVersion": 1, "action": "probe"}),
            env=machine.env(), text=True, capture_output=True, timeout=20)
        self.assertEqual(response.returncode, 1)
        reply = json.loads(response.stdout)
        self.assertFalse(reply["ok"])
        self.assertTrue(reply["uncertain"])
        self.assertFalse(machine.binary.exists())

    def test_unattended_channel_and_explicit_consent_receipt(self):
        machine = self.machine()
        reply = machine.json(["install"], extra={"RAFT_COMPUTER_OPERATION_ID": "channel-consent"})
        self.assertEqual(reply["receipt"]["targetVersion"], "1.1.0")
        self.assertEqual(reply["receipt"]["presence"], "unattended")
        self.assertTrue(reply["receipt"]["approvedBy"])
        self.assertEqual(machine.self_version(), "1.1.0")
        self.assertIsNone(machine.live())
        self.assertEqual((machine.install_dir / "photon_rs_bg.wasm").read_bytes(), self.server.sidecar)
        self.assertEqual(machine.receipt("channel-consent"), reply["receipt"])
        self.assertEqual(sum("/updates/check?" in path for path in self.server.requests), 1)
        self.assertFalse(any("/computer/" in path or "manifest.json" in path for path in self.server.requests))

    def test_fresh_and_cold_upgrade_preserve_stopped_state(self):
        machine = self.machine()
        installed = machine.json(["install", "--version", "1.0.0"])
        self.assertNotIn("Next:", installed["line"])
        self.assertIsNone(installed["receipt"]["nextStep"])
        repeated = machine.json(["install", "--version", "1.0.0"])
        self.assertEqual(repeated["receipt"]["outcome"], "up-to-date")
        self.assertNotIn("Next:", repeated["line"])
        self.assertIsNone(repeated["receipt"]["nextStep"])
        upgraded = machine.json(["upgrade", "--version", "1.1.0"])
        self.assertEqual(
            upgraded["line"],
            "Upgraded 1.0.0 to 1.1.0. The service remains stopped. "
            "Run raft-computer start to start it.",
        )
        self.assertNotIn("Next:", upgraded["line"])
        self.assertIsNone(upgraded["receipt"]["nextStep"])
        self.assertNotIn("It is running.", upgraded["line"])
        self.assertEqual(machine.self_version(), "1.1.0")
        self.assertIsNone(machine.live())
        failed = machine.json(["upgrade", "--version", "1.3.0"], expected=1)
        self.assertEqual(failed["receipt"]["outcome"], "failed", "wrong self-version must fail before handover")
        # The native installer is an internal detail: the failure line carries
        # no binary name and no path, and tells the user to repeat the command
        # they already have (the entry script resumes unresolved work itself).
        line = failed["line"]
        self.assertIn("Run the same install command again", line)
        self.assertNotIn("installer", line.lower())
        self.assertNotIn(str(machine.state), line)
        self.assertNotIn(str(machine.home), line)
        self.assertEqual(machine.self_version(), "1.1.0")
        self.assertIsNone(machine.live())

    def test_cold_upgrade_human_output_explains_how_to_start(self):
        machine = self.machine()
        machine.json(["install", "--version", "1.0.0"])
        upgraded = machine.run(["upgrade", "--version", "1.1.0"])
        self.assertEqual(upgraded.returncode, 0, upgraded.stdout + upgraded.stderr)
        self.assertEqual(
            upgraded.stdout.strip(),
            "Upgraded 1.0.0 to 1.1.0. The service remains stopped. "
            "Run raft-computer start to start it.",
        )
        self.assertEqual(machine.self_version(), "1.1.0")
        self.assertIsNone(machine.live())

    def test_failure_line_never_names_the_installer_even_with_hostile_home(self):
        # A home containing spaces, a literal $ and a single quote used to be
        # rendered into a paste-ready command. Now no path is rendered at all:
        # the line must not leak the home, the state directory or the binary.
        machine = Machine(self.server, prefix="rci $HOME it's ")
        self.addCleanup(machine.close)
        self.assertTrue(all(c in str(machine.home) for c in " $'"), machine.home)
        machine.json(["install", "--version", "1.0.0"])
        failed = machine.json(["upgrade", "--version", "1.3.0"], expected=1)
        self.assertEqual(failed["receipt"]["outcome"], "failed")
        self.assert_failure_contract(failed)
        # 1.3.0 reports 9.9.9: its first check failed, before anything changed.
        self.assertEqual(failed["code"], "candidate_check_failed")
        self.assertIn("diagnostic", failed["receipt"]["detail"])
        phases = json.loads(failed["receipt"]["detail"]["phasesMs"])
        self.assertIn("candidate_check", phases)
        self.assertNotIn("handover", phases)
        self.assertTrue(all(isinstance(ms, int) and ms >= 0 for ms in phases.values()), phases)
        line = failed["line"]
        self.assertIn("Run the same install command again", line)
        self.assertNotIn("installer", line.lower())
        self.assertNotIn(str(machine.home), line)
        self.assertNotIn(str(machine.state), line)
        self.assertEqual(machine.self_version(), "1.0.0")

    def test_warm_upgrade_replay_and_live_rollback(self):
        machine = self.machine()
        machine.json(["install", "--version", "1.0.0"])
        before = machine.login_start()
        first = machine.json(["upgrade", "--version", "1.1.0"], extra={"RAFT_COMPUTER_OPERATION_ID": "warm"})
        self.assertIn("It is running.", first["line"])
        self.assertNotIn("raft-computer start", first["line"])
        dead = json.loads(first["receipt"]["detail"]["deadProcessIdentities"])
        self.assertTrue(any(identity.startswith(f"pid:{before['pid']}:created:") for identity in dead))
        live = machine.live()
        self.assertEqual(live["version"], "1.1.0")
        self.assertNotEqual(live["generation"], before["generation"])
        downloads = len(self.server.requests)
        replay = machine.json(["upgrade", "--version", "1.1.0"], extra={"RAFT_COMPUTER_OPERATION_ID": "warm"})
        self.assertEqual(replay["receipt"], first["receipt"])
        self.assertEqual(machine.live(), live)
        self.assertEqual(len(self.server.requests), downloads)
        conflict = machine.json(["upgrade", "--version", "1.0.0"], expected=2, extra={"RAFT_COMPUTER_OPERATION_ID": "warm"})
        self.assertIsNone(conflict["receipt"])
        self.assertIn("env -u RAFT_COMPUTER_OPERATION_ID -u RAFT_COMPUTER_APPROVED_BY", conflict["line"])
        self.assertEqual(machine.live(), live)
        for candidate in ("1.2.0", "1.5.0"):
            with self.subTest(candidate=candidate):
                failed = machine.json(["upgrade", "--version", candidate], expected=1)
                self.assertEqual(failed["receipt"]["outcome"], "rolled-back")
                self.assertEqual(machine.live()["version"], "1.1.0")
        healthy = machine.live()
        failed = machine.json(["upgrade", "--version", "1.3.0"], expected=1)
        self.assertEqual(failed["receipt"]["outcome"], "failed")
        self.assertEqual(machine.live(), healthy, "candidate precheck must not restart the old service")

    def test_release_candidates_are_identified_by_release_name_across_upgrade_and_rollback(self):
        machine = self.machine()
        machine.json(["install", "--version", "1.7.0-rc.1"])
        machine.login_start()
        self.assertEqual(machine.self_version(), "1.7.0")
        # rc.1 -> rc.2 is an upgrade; the running service reports 1.7.0 and
        # reads back as rc.2.
        upgraded = machine.json(["upgrade", "--version", "1.7.0-rc.2"])
        self.assertEqual(upgraded["receipt"]["outcome"], "promoted")
        self.assertEqual(upgraded["receipt"]["targetVersion"], "1.7.0-rc.2")
        # The stable slot holds rc.2 (Managed under its release name): the
        # same candidate again is up to date, not a reinstall.
        same = machine.json(["upgrade", "--version", "1.7.0-rc.2"])
        self.assertEqual(same["receipt"]["outcome"], "up-to-date")
        # A failing rc.3 rolls back to the rc.2 slot, whose program reports 1.7.0.
        healthy = machine.live()
        failed = machine.json(["upgrade", "--version", "1.7.0-rc.3"], expected=1)
        self.assertEqual(failed["receipt"]["outcome"], "rolled-back")
        self.assertEqual(machine.live()["version"], "1.7.0")
        self.assertNotEqual(machine.live()["generation"], healthy["generation"])
        again = machine.json(["upgrade", "--version", "1.7.0-rc.2"])
        self.assertEqual(again["receipt"]["outcome"], "up-to-date")
        # The stable release of the same version is newer than its candidate;
        # back to a candidate is then a downgrade.
        stable = machine.json(["upgrade", "--version", "1.7.0"])
        self.assertEqual(stable["receipt"]["outcome"], "promoted")
        self.assertEqual(stable["receipt"]["targetVersion"], "1.7.0")
        refused = machine.json(["upgrade", "--version", "1.7.0-rc.2"], expected=2)
        self.assertEqual(refused["code"], "downgrade_not_allowed")
        self.assertEqual(machine.self_version(), "1.7.0")

    def test_replay_is_history_and_status_is_live(self):
        machine = self.machine()
        machine.json(["install", "--version", "1.0.0"])
        machine.login_start()
        original = machine.json(["upgrade", "--version", "1.1.0"], extra={"RAFT_COMPUTER_OPERATION_ID": "history"})
        machine.product(["stop"])
        repeated = machine.json(["upgrade", "--version", "1.1.0"], extra={"RAFT_COMPUTER_OPERATION_ID": "history"})
        self.assertEqual(repeated["receipt"], original["receipt"])
        self.assertIn("Previous operation:", repeated["line"])
        self.assertIn("Run the same install command again", repeated["line"])
        self.assertNotIn("installer", repeated["line"].lower())
        self.assertIsNone(machine.live())
        status = machine.json(["status"], extra={"RAFT_COMPUTER_OPERATION_ID": "history"})
        self.assertIn("stopped", status["line"])
        self.assertIsNone(status["receipt"])
        self.assertIsNone(machine.live())

    def test_completed_rollback_does_not_restart_later_stopped_service(self):
        machine = self.machine()
        machine.json(["install", "--version", "1.0.0"])
        machine.login_start()
        machine.json(["upgrade", "--version", "1.2.0"], expected=1)
        machine.product(["stop"])
        machine.json(["recover"])
        machine.json(["upgrade", "--version", "1.1.0"])
        self.assertIsNone(machine.live())
        self.assertEqual(machine.self_version(), "1.1.0")

    def test_up_to_date_and_downgrade_policy(self):
        machine = self.machine()
        machine.json(["install", "--version", "1.1.0"])
        before = machine.login_start()
        seen = len(self.server.requests)
        reply = machine.json(["upgrade", "--version", "1.1.0"])
        self.assertEqual(reply["receipt"]["outcome"], "up-to-date")
        self.assertEqual(reply["receipt"]["line"], "1.1.0 is already installed. It is running.")
        self.assertEqual(reply["receipt"]["detail"]["readback"], "service")
        # Decided before any download: only the release lookup was made.
        self.assertFalse(any("/dl/" in path for path in self.server.requests[seen:]), self.server.requests[seen:])
        machine.json(["upgrade", "--version", "1.0.0"], expected=2)
        self.assertEqual(machine.live(), before)
        machine.json(["upgrade", "--version", "1.0.0", "--allow-downgrade"])
        self.assertEqual(machine.live()["version"], "1.0.0")

    def test_adoption_preserves_running_and_stopped_modes(self):
        for running in (False, True):
            with self.subTest(running=running):
                machine = self.machine()
                machine.preinstall("1.0.0", running=running)
                self.assertFalse(machine.k.exists())
                machine.json(["upgrade", "--version", "1.1.0"])
                self.assertEqual(machine.self_version(), "1.1.0")
                self.assertEqual(machine.live() is not None, running)
        same = self.machine()
        same.preinstall("1.1.0")
        reply = same.json(["upgrade", "--version", "1.1.0"])
        self.assertEqual(reply["receipt"]["outcome"], "up-to-date")

    def test_legacy_without_status_is_upgraded_by_process_identity(self):
        for running in (False, True):
            with self.subTest(running=running):
                machine, unrelated = self.machine(), self.machine()
                machine.preinstall("0.9.0", running=running)
                unrelated.preinstall("0.9.0", running=True)
                other = unrelated.live()
                payload = machine.home / "user-data"
                payload.write_bytes(b"preserve application data")
                old = machine.live()
                result = machine.json(["upgrade", "--version", "1.1.0"])
                self.assertEqual(result["receipt"]["outcome"], "promoted")
                self.assertEqual(machine.self_version(), "1.1.0")
                self.assertEqual(machine.live() is not None, running)
                if running:
                    self.assertEqual(machine.live()["version"], "1.1.0")
                    self.assertNotEqual(machine.live()["generation"], old["generation"])
                    state = json.loads((machine.state / "product-state.json").read_text())
                    self.assertIn(old["pid"], state["forcedStops"])
                self.assertEqual(unrelated.live(), other)
                self.assertEqual(payload.read_bytes(), b"preserve application data")

    def test_forced_stop_records_identity_and_leaves_unrelated_service(self):
        machine, other = self.machine(), self.machine()
        machine.preinstall("1.4.0", running=True)
        other.preinstall("1.0.0", running=True)
        before, unrelated = machine.live(), other.live()
        machine.json(["upgrade", "--version", "1.1.0", "--allow-downgrade"])
        state = json.loads((machine.state / "product-state.json").read_text())
        self.assertIn(before["pid"], state["forcedStops"])
        self.assertEqual(machine.live()["version"], "1.1.0")
        self.assertEqual(other.live(), unrelated)

    def test_foreign_manager_and_healthy_repair_are_held(self):
        machine = self.machine()
        machine.json(["repair", "--version", "1.0.0"], expected=2)
        script = b"#!/usr/bin/env node\n// historical package-manager shim; never executed\n"
        machine.binary.write_bytes(script)
        machine.binary.chmod(0o755)
        self.server.requests.clear()
        for action in (["status"], ["install", "--version", "1.1.0"], ["repair", "--version", "1.1.0"]):
            result = machine.json(action, expected=2)
            self.assertEqual(machine.binary.read_bytes(), script)
            self.assertEqual(
                result["line"],
                f"Not done: Raft Computer at {machine.binary} is managed by a script package manager. "
                "Update it with a script package manager.",
            )
            self.assertEqual(
                result["reason"],
                f"Raft Computer at {machine.binary} is managed by a script package manager",
            )
            self.assertEqual(runtime_offenders(result["line"]), [])
            self.assertNotIn("remove", result["line"])
        self.assertEqual(self.server.requests, [])

        if not WINDOWS:
            linked = self.machine()
            linked.preinstall("1.0.0")
            linked.sidecar = linked.install_dir / "photon_rs_bg.wasm"
            linked.sidecar.unlink()
            target = linked.home / "foreign-support-file"
            target.write_bytes(self.server.sidecar)
            linked.sidecar.symlink_to(target)
            result = linked.json(["status"], expected=2)
            self.assertEqual(
                result["line"],
                "Not done: Raft Computer's installation is managed by another tool.",
            )
            self.assertEqual(
                result["reason"],
                "Raft Computer's installation is managed by another tool",
            )
            self.assertEqual(runtime_offenders(result["line"]), [])
            self.assertNotIn(str(linked.sidecar), result["line"])

    def test_broken_states_are_repaired_then_recovery_payloads_are_removed(self):
        def damage_artifact(machine):
            (machine.k / "slots/stable/artifact.bin").unlink()

        mutations = {
            "artifact": damage_artifact,
            "empty-version": lambda m: (m.k / "slots/stable/VERSION").write_text(""),
            "journal": lambda m: (m.k / "journal.jsonl").write_text('{"seq":1}\n{invalid\n'),
            "operation": lambda m: (m.k / "operation.json").write_text('{"formatVersion":99}'),
        }
        for name, mutate in mutations.items():
            with self.subTest(name=name):
                machine = self.machine()
                machine.json(["install", "--version", "1.0.0"])
                user_data = machine.home / "product-identity"
                user_data.write_bytes(b"synthetic identity to preserve")
                mutate(machine)
                result = machine.json(["install", "--version", "1.1.0"])
                self.assertEqual(result["receipt"]["outcome"], "repaired")
                kept = Path(result["receipt"]["detail"]["quarantine"])
                self.assertFalse(kept.exists(), "verified repair must remove old installation copies")
                self.assertEqual(user_data.read_bytes(), b"synthetic identity to preserve")
                self.assertEqual(machine.self_version(), "1.1.0")
                self.assertIsNone(machine.live())
        junk = self.machine()
        junk.k.mkdir(parents=True)
        (junk.k / "operation.json").write_text("unreadable")
        junk.json(["install", "--version", "1.0.0"])
        self.assertEqual(junk.self_version(), "1.0.0")

    def test_failed_repair_keeps_unresolved_and_download_precedes_stop(self):
        machine = self.machine()
        machine.json(["install", "--version", "1.0.0"])
        before = machine.login_start()
        old_binary = machine.binary.read_bytes()
        (machine.k / "operation.json").write_text("broken")
        self.server.wrong_hash.add("1.1.0")
        failed = machine.json(["repair", "--version", "1.1.0"], expected=1)
        self.assertEqual(failed["receipt"]["outcome"], "failed")
        self.assertTrue(failed["receipt"]["detail"]["diagnostic"])
        self.assertEqual(machine.binary.read_bytes(), old_binary)
        self.assertEqual(machine.live(), before)
        self.assertFalse((machine.state / "quarantine").exists())
        machine.json(["status"], expected=3)
        self.server.wrong_hash.clear()
        machine.json(["repair", "--version", "1.1.0"])
        self.assertEqual(machine.live()["version"], "1.1.0")

    def test_refusal_behind_an_unresolved_installation_fails_with_its_own_code(self):
        # A request that stops before it starts anything (here its release
        # cannot be resolved) while an earlier installation is unresolved:
        # it changed nothing, so it fails with earlier_recovery_pending
        # instead of reading as unresolved itself.
        machine = self.machine()
        machine.json(["install", "--version", "1.1.0"])
        before = machine.login_start()
        old_binary = machine.binary.read_bytes()
        (machine.k / "operation.json").write_text("broken")
        refused = machine.json(["upgrade", "--version", "9.9.9"], expected=1)
        self.assert_failure_contract(refused)
        self.assertEqual(refused["code"], "earlier_recovery_pending")
        self.assertEqual(refused["receipt"]["outcome"], "failed")
        self.assertEqual(refused["receipt"]["detail"]["requestCode"], "release_resolution_failed")
        self.assertIn("returned HTTP 404", refused["line"])
        self.assertNotIn("An earlier installation could not be recovered", refused["reason"])
        self.assertEqual(machine.binary.read_bytes(), old_binary)
        self.assertEqual(machine.live(), before)
        # The earlier installation still needs its repair, which still works.
        machine.json(["status"], expected=3)
        machine.json(["repair", "--version", "1.1.0"])
        self.assertEqual(machine.live()["version"], "1.1.0")

    def test_a_refused_repair_says_why_and_the_next_request_repairs(self):
        # An earlier installation is unfinished, so every request is a repair,
        # and something refuses it before anything is stopped (here a Raft
        # Desktop registration this version does not know). It used to report
        # only "An earlier installation could not be recovered" each time.
        machine = self.machine()
        machine.json(["install", "--version", "1.0.0"])
        before = machine.login_start()
        owner = machine.home / "computer/host-lifecycle-owner.json"
        owner.write_text('{"formatVersion":99}')
        healthy = machine.json(["upgrade", "--version", "1.1.0"], expected=2)
        (machine.k / "operation.json").write_text("broken")
        for _ in range(2):
            refused = machine.json(["upgrade", "--version", "1.1.0"], expected=2)
            self.assert_failure_contract(refused)
            self.assertEqual(refused["code"], "installation_held")
            self.assertEqual(refused["receipt"]["outcome"], "held")
            self.assertEqual(refused["reason"], healthy["reason"])
            self.assertIn("Update Computer from Raft Desktop", refused["reason"])
            self.assertEqual(machine.live(), before)
            machine.json(["status"], expected=3)
        owner.unlink()
        repaired = machine.json(["upgrade", "--version", "1.1.0"])
        self.assertEqual(repaired["receipt"]["outcome"], "repaired")
        self.assertEqual(machine.live()["version"], "1.1.0")

    def test_a_repair_that_cannot_download_says_so_and_uses_a_package_already_here(self):
        # The next request repairs from the start, and a package fetched ahead
        # of the upgrade is used: the connection that fails is not needed.
        machine = self.machine()
        machine.json(["install", "--version", "1.0.0"])
        before = machine.login_start()
        (machine.k / "operation.json").write_text("broken")
        self.server.download_redirect = True
        self.addCleanup(setattr, self.server, "download_redirect", False)
        for _ in range(2):
            failed = machine.json(["upgrade", "--version", "1.1.0"], expected=1)
            self.assert_failure_contract(failed)
            self.assertEqual(failed["code"], "download_failed")
            self.assertNotIn("An earlier installation could not be recovered", failed["reason"])
            self.assertTrue(failed["receipt"]["detail"]["diagnostic"])
            self.assertEqual(machine.live(), before)
        package = self.server.releases["1.1.0"]
        ahead = machine.state / "prefetch/1.1.0" / hashlib.sha256(package).hexdigest()
        ahead.parent.mkdir(parents=True)
        ahead.write_bytes(package)
        support = machine.state / "sidecars/1.1.0/photon_rs_bg.wasm"
        support.parent.mkdir(parents=True, exist_ok=True)
        support.write_bytes(self.server.sidecar)
        repaired = machine.json(["upgrade", "--version", "1.1.0"])
        self.assertEqual(repaired["receipt"]["outcome"], "repaired")
        self.assertEqual(machine.live()["version"], "1.1.0")

    def leave_settlement(self, machine, command, version):
        # What a request leaves when it could not recover an earlier
        # installation; returns the environment that continues it.
        (machine.k / "operation.json").write_text("broken")
        ident = "settlement-retry"
        operation = machine.state / "operations" / hashlib.sha256(ident.encode()).hexdigest()
        operation.mkdir(parents=True)
        (operation / "settlement-failed.json").write_text(json.dumps({
            "protocolVersion": 1, "id": ident, "command": command, "version": version,
            "channel": None, "yes": True, "allowDowngrade": False, "presence": "unattended",
            "approvedBy": "unattended invocation", "recoveryOnly": False,
        }))
        return {"RAFT_COMPUTER_OPERATION_ID": ident}

    def test_refusal_after_this_requests_own_recovery_attempt_stays_unresolved(self):
        # The supervisor's next worker after a failed settlement (its
        # settlement record exists) has already attempted recovery: a refusal
        # there stays unresolved (exit 3), so the supervisor keeps going.
        machine = self.machine()
        machine.json(["install", "--version", "1.1.0"])
        before = machine.login_start()
        extra = self.leave_settlement(machine, "upgrade", "9.9.9")
        result = machine.json(["upgrade", "--version", "9.9.9"], expected=3, extra=extra)
        self.assert_failure_contract(result)
        self.assertEqual(result["code"], "recovery_unresolved")
        self.assertEqual(result["receipt"]["outcome"], "unresolved")
        self.assertEqual(result["receipt"]["detail"]["requestCode"], "release_resolution_failed")
        self.assertEqual(machine.live(), before)

    def interrupt_at_published_check(self, machine, args, version):
        # Kill the supervisor and then its worker while the worker waits for
        # the published program's first `--version`, so nothing recovers it.
        gate = machine.home / "published.gate"
        extra = {"RAFT_COMPUTER_OPERATION_ID": "interrupted", "RCI_FIXTURE_PUBLISHED_GATE": str(gate),
            "RCI_FIXTURE_PUBLISHED_PATH": str(machine.binary), "RCI_FIXTURE_PUBLISHED_VERSION": version}
        supervisor = subprocess.Popen(machine.command([*args, "--json"]), env=machine.env(extra),
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        gated = None
        try:
            wait_for(lambda: gate_pid(gate) is not None)
            gated = gate_pid(gate)
            worker = json.loads((machine.state / "gate/upgrade.lock").read_text())["pid"]
            self.assertNotIn(worker, (os.getpid(), supervisor.pid, 0, 1))
            for pid in (supervisor.pid, worker):
                if WINDOWS:
                    subprocess.run(["taskkill", "/PID", str(pid), "/F"], check=True, capture_output=True)
                else:
                    os.kill(pid, signal.SIGKILL)
        finally:
            gate.with_suffix(".release").touch()
            if supervisor.poll() is None:
                supervisor.kill()
            supervisor.communicate(timeout=20)
            # The gated `--version` outlives the killed worker; let it exit
            # before the next request checks for product processes.
            if gated is not None:
                wait_for(lambda: not process_alive(gated))

    def assert_refusal_stays_unresolved(self, machine):
        # Exit 3 lets the supervisor go on to its next worker, whose reply is
        # the one returned; the refusing worker's own receipt is on disk.
        result = machine.json(["upgrade", "--version", "9.9.9"], expected=3,
            extra={"RAFT_COMPUTER_OPERATION_ID": "refused"})
        self.assert_failure_contract(result)
        self.assertEqual(result["code"], "recovery_unresolved")
        refused = machine.receipt("refused")
        self.assertEqual(refused["outcome"], "unresolved")
        self.assertEqual(refused["code"], "recovery_unresolved")
        self.assertEqual(refused["detail"]["requestCode"], "release_resolution_failed")

    def test_refusal_after_resuming_an_earlier_operation_stays_unresolved(self):
        # This request resumes an interrupted install, which finishes; the K
        # record it does not use is unreadable, so the installation is still
        # unresolved when the request's own release cannot be resolved. It
        # attempted recovery, so it stays unresolved (exit 3) instead of
        # failing with earlier_recovery_pending.
        machine = self.machine()
        self.interrupt_at_published_check(machine, ["install", "--version", "1.1.0"], "1.1.0")
        (machine.k / "operation.json").write_text("broken")
        self.assert_refusal_stays_unresolved(machine)
        interrupted = machine.receipt("interrupted")
        self.assertEqual(interrupted["outcome"], "installed", msg=interrupted.get("detail"))
        self.assertEqual(machine.self_version(), "1.1.0")

    def test_refusal_after_settling_k_stays_unresolved(self):
        # An upgrade interrupted inside K's handover, whose installer record is
        # unreadable: this request's settlement runs K's recovery (rolling the
        # upgrade back), so its refusal stays unresolved (exit 3).
        machine = self.machine()
        machine.json(["install", "--version", "1.0.0"])
        self.interrupt_at_published_check(machine, ["upgrade", "--version", "1.1.0"], "1.1.0")
        self.assertIsNone(json.loads((machine.k / "operation.json").read_text())["outcome"])
        (machine.state / "active.json").write_text("unreadable")
        self.assert_refusal_stays_unresolved(machine)
        self.assertIsNotNone(json.loads((machine.k / "operation.json").read_text())["outcome"])
        self.assertEqual(machine.self_version(), "1.0.0")

    def test_fresh_install_gives_the_published_program_more_than_20_s(self):
        # The published program's first `--version` answers after 21 s: past
        # the routine 20 s budget, within the first-run one. With 20 s the
        # check times out and the supervisor's next worker repeats it after the
        # release, so the install would still succeed: the measured verify
        # phase is what shows one check lasted that long and passed.
        machine = self.machine()
        gate = machine.home / "published.gate"
        extra = {"RCI_FIXTURE_PUBLISHED_GATE": str(gate), "RCI_FIXTURE_PUBLISHED_PATH": str(machine.binary),
            "RCI_FIXTURE_PUBLISHED_VERSION": "1.1.0"}
        install = subprocess.Popen(machine.command(["install", "--version", "1.1.0", "--json"]),
            env=machine.env(extra), stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        try:
            wait_for(gate.exists)
            with self.assertRaises(subprocess.TimeoutExpired):
                install.wait(timeout=21)
            gate.with_suffix(".release").touch()
            stdout, stderr = install.communicate(timeout=60)
        finally:
            gate.with_suffix(".release").touch()
            if install.poll() is None:
                install.kill()
                install.communicate(timeout=20)
        self.assertEqual(install.returncode, 0, stdout + stderr)
        receipt = json.loads(stdout)["receipt"]
        self.assertGreaterEqual(json.loads(receipt["detail"]["phasesMs"])["verify"], 21000)
        self.assertEqual(machine.self_version(), "1.1.0")

    def test_installer_metadata_damage_is_reported_then_cleaned_after_repair(self):
        for damaged in ("active", "plan", "receipt"):
            with self.subTest(damaged=damaged):
                machine = self.machine()
                machine.json(["install", "--version", "1.0.0"],
                    extra={"RAFT_COMPUTER_OPERATION_ID": "original"})
                active = machine.state / "active.json"
                active.write_text(json.dumps({"formatVersion": 1, "id": "original"}))
                paths = {
                    "active": active,
                    "plan": machine.state / "operations" / sha(b"original") / "plan.json",
                    "receipt": machine.state / "receipts" / (sha(b"original") + ".json"),
                }
                broken = b"{damaged installer metadata"
                paths[damaged].parent.mkdir(parents=True, exist_ok=True)
                paths[damaged].write_bytes(broken)
                if damaged == "plan":
                    # This plan still matters: no terminal receipt proves that
                    # its operation finished. Completed old plans are tested below.
                    (machine.state / "receipts" / (sha(b"original") + ".json")).unlink()
                self.server.requests.clear()
                observed = machine.json(["status"], expected=3)
                self.assertEqual(observed["world"]["kind"], "broken")
                self.assertEqual(self.server.requests, [], "status recovery must remain offline")
                result = machine.json(["repair", "--version", "1.1.0"])
                self.assertEqual(result["receipt"]["outcome"], "repaired")
                preserved = Path(result["receipt"]["detail"]["metadataQuarantine"])
                self.assertFalse(preserved.exists(), "obsolete metadata backup must not accumulate")
                self.assertFalse((machine.state / "metadata-damage.json").exists())
                self.assertEqual(machine.json(["status"])["world"]["kind"], "managed")
                self.assertIsNone(machine.live())

    def test_sidecar_damage_is_repaired_and_obsolete_cache_is_removed(self):
        for damaged in ("missing", "installed", "identity"):
            with self.subTest(damaged=damaged):
                machine = self.machine()
                machine.json(["install", "--version", "1.0.0"])
                sidecar = machine.install_dir / "photon_rs_bg.wasm"
                if damaged == "missing":
                    sidecar.unlink()
                elif damaged == "installed":
                    sidecar.write_bytes(b"damaged sidecar")
                else:
                    (machine.state / "sidecars/1.0.0/identity.json").write_bytes(b"{damaged cache")
                self.assertEqual(machine.json(["status"], expected=3)["world"]["kind"], "broken")
                result = machine.json(["repair", "--version", "1.0.0"])
                self.assertEqual(result["receipt"]["outcome"], "repaired")
                kept = Path(result["receipt"]["detail"]["sidecarQuarantine"])
                self.assertFalse(kept.exists())
                self.assertEqual(sidecar.read_bytes(), self.server.sidecar)
                self.assertIsNone(machine.live())

    def test_unresolved_repair_keeps_payloads_until_verified_replacement(self):
        machine = self.machine()
        machine.json(["install", "--version", "1.0.0"])
        machine.login_start()
        (machine.k / "operation.json").write_text("broken")
        result = machine.json(["repair", "--version", "1.2.0"], expected=3)
        self.assertEqual(result["receipt"]["outcome"], "unresolved")
        self.assertTrue((machine.state / "quarantine").exists())
        self.assertTrue(list((machine.state / "operations").glob("*/artifact.bin")))
        self.assertTrue(list((machine.state / "scratch/supervisors").glob("operation-*")))
        completed = machine.json(["repair", "--version", "1.1.0", "--allow-downgrade"])
        self.assertEqual(completed["receipt"]["outcome"], "repaired")
        self.assertEqual(machine.live()["version"], "1.1.0")
        self.assertFalse((machine.state / "quarantine").exists())
        self.assertFalse((machine.state / "operations").exists())
        self.assertFalse((machine.k / "incoming").exists())
        self.assertEqual(sorted(p.name for p in (machine.state / "sidecars").iterdir()), ["1.1.0"])
        self.assertEqual(list((machine.state / "scratch/supervisors").glob("operation-*")), [])

    def test_completed_cleanup_retries_without_installing_again(self):
        machine = self.machine()
        machine.json(["install", "--version", "1.0.0"], extra={"RAFT_COMPUTER_OPERATION_ID": "cleanup-retry"})
        current = machine.binary.read_bytes()
        user_data = machine.home / "user-data"
        user_data.write_text("keep me")
        obsolete = [machine.state / "quarantine/old", machine.state / "operations/old",
            machine.k / "incoming/old", machine.state / "sidecars/0.9.0"]
        for directory in obsolete:
            directory.mkdir(parents=True, exist_ok=True)
            (directory / "payload").write_bytes(b"obsolete")
        (machine.state / "cleanup.json").write_text(json.dumps({"formatVersion": 1, "receiptId": "cleanup-retry"}))
        self.server.requests.clear()
        machine.json(["status"])
        self.assertEqual(self.server.requests, [], "cleanup must not need the network")
        self.assertEqual(machine.binary.read_bytes(), current)
        self.assertEqual(user_data.read_text(), "keep me")
        self.assertTrue((machine.state / "sidecars/1.0.0").exists())
        self.assertFalse((machine.state / "cleanup.json").exists())
        for directory in obsolete:
            self.assertFalse(directory.exists())

    def test_terminal_cleanup_write_failure_does_not_fail_or_restart_installation(self):
        machine = self.machine()
        blocked = machine.state / "cleanup.json"
        blocked.mkdir(parents=True)
        completed = machine.json(["install", "--version", "1.0.0"])
        self.assertEqual(completed["receipt"]["outcome"], "installed")
        self.assertTrue((machine.state / "active.json").exists(), "retain recovery pointer until housekeeping is scheduled")
        live = machine.login_start()
        blocked.rmdir()
        self.server.requests.clear()
        machine.json(["status"])
        self.assertEqual(machine.live(), live, "terminal recovery must not restart a user-started service")
        self.assertEqual(self.server.requests, [])
        self.assertFalse((machine.state / "active.json").exists())
        self.assertFalse((machine.state / "operations").exists())
        self.assertFalse(blocked.exists())

    def test_terminal_replay_rebuilds_missing_or_bad_cleanup_request(self):
        for pending in (None, "broken cleanup request"):
            with self.subTest(pending=pending):
                machine = self.machine()
                args = ["install", "--version", "1.0.0"]
                env = {"RAFT_COMPUTER_OPERATION_ID": "terminal-cleanup"}
                completed = machine.json(args, extra=env)
                live = machine.login_start()
                obsolete = machine.state / "operations/abandoned"
                obsolete.mkdir(parents=True)
                (obsolete / "payload").write_bytes(b"old download")
                if pending is not None:
                    (machine.state / "cleanup.json").write_text(pending)
                self.server.requests.clear()
                replay = machine.json(args, extra=env)
                self.assertEqual(replay["receipt"], completed["receipt"])
                self.assertEqual(machine.live(), live, "cleanup must not restart the service")
                self.assertEqual(self.server.requests, [], "cleanup must not download or reinstall")
                self.assertFalse(obsolete.exists())
                self.assertFalse((machine.state / "cleanup.json").exists())

    def test_terminal_receipt_settles_missing_or_bad_plan_before_status(self):
        for old_plan in (None, "damaged old plan"):
            with self.subTest(old_plan=old_plan):
                machine = self.machine()
                ident = "completed-plan"
                completed = machine.json(["install", "--version", "1.0.0"], extra={"RAFT_COMPUTER_OPERATION_ID": ident})
                live = machine.login_start()
                (machine.state / "active.json").write_text(json.dumps({"formatVersion": 1, "id": ident}))
                directory = machine.state / "operations" / sha(ident.encode())
                directory.mkdir(parents=True, exist_ok=True)
                (directory / "artifact.bin").write_bytes(b"obsolete download")
                if old_plan is not None:
                    (directory / "plan.json").write_text(old_plan)
                before = (machine.state / "receipts" / (sha(ident.encode()) + ".json")).read_bytes()
                self.server.requests.clear()
                status = machine.json(["status"])
                self.assertEqual(status["world"]["kind"], "managed")
                self.assertEqual(machine.live(), live)
                self.assertEqual(self.server.requests, [])
                self.assertFalse((machine.state / "active.json").exists())
                self.assertFalse(directory.exists())
                self.assertFalse((machine.state / "metadata-damage.json").exists())
                self.assertEqual(machine.receipt(ident), completed["receipt"])
                self.assertEqual((machine.state / "receipts" / (sha(ident.encode()) + ".json")).read_bytes(), before)

    def test_old_unreadable_receipt_does_not_poison_live_installation(self):
        machine = self.machine()
        env = {"RAFT_COMPUTER_OPERATION_ID": "old-unreadable"}
        machine.json(["install", "--version", "1.0.0"], extra=env)
        live = machine.login_start()
        receipt = machine.state / "receipts" / (sha(b"old-unreadable") + ".json")
        receipt.write_bytes(b"damaged old receipt")
        self.server.requests.clear()
        machine.json(["install", "--version", "1.0.0"], expected=3, extra=env)
        self.assertFalse((machine.state / "metadata-damage.json").exists())
        self.assertEqual(machine.json(["status"])["world"]["kind"], "managed")
        self.assertEqual(machine.live(), live)
        self.assertEqual(receipt.read_bytes(), b"damaged old receipt")
        self.assertEqual(self.server.requests, [])

    def test_bad_sources_fail_before_publication(self):
        cases = (
            ("authority", {"RAFT_COMPUTER_HANDS_ORIGIN": "http://127.0.0.1:9"}),
        )
        for name, extra in cases:
            with self.subTest(name=name):
                machine = self.machine()
                failed = machine.json(["install"], expected=1, extra=extra)
                self.assert_failure_contract(failed)
                self.assertEqual(failed["code"], "release_resolution_failed")
                self.assertFalse(machine.binary.exists())
        self.server.authority_lies.add("1.1.0")
        machine = self.machine()
        self.server.requests.clear()
        machine.json(["install"], expected=1)
        self.assertFalse(any(path.endswith("/raft-computer") for path in self.server.requests))
        self.server.authority_lies.clear()
        self.server.authority_changes.clear()
        self.server.gzip_versions.clear()
        self.server.manifest_changes["1.1.0"] = lambda m: m["targets"][TARGET].update(file="../outside")
        machine = self.machine()
        machine.json(["install", "--version", "1.1.0"], expected=1)
        self.assertFalse(machine.binary.exists())

    def test_top_level_failure_never_names_the_installer(self):
        # An error before any command runs (here: the user home is not an
        # absolute path, rejected by Config::load) is reported by main() itself.
        # That path had no test and still said "Installer:". Neither stream may
        # name the binary; the user is told the installation could not finish.
        machine = self.machine()
        key = "USERPROFILE" if WINDOWS else "HOME"
        result = machine.run(["status"], extra={key: "relative-home"})
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        out = result.stdout + result.stderr
        self.assertIn(
            "The installation could not finish. Run the same install command again.",
            result.stderr,
        )
        self.assertNotIn("user home must be absolute", out)
        self.assertNotIn("installer", out.lower(), out)
        self.assertEqual(runtime_offenders(out), [])

    @unittest.skipIf(WINDOWS or os.geteuid() == 0, "Unix permissions; root bypasses them")
    def test_unwritable_state_home_names_the_folder_and_the_fix_before_downloading(self):
        # #proj-raft-computer:#44: a state home this user cannot write used to
        # print only "could not finish ... run it again", which fails the same
        # way every time, and --json printed nothing on stdout.
        machine = self.machine()
        blocked = machine.home / "computer"
        blocked.mkdir()
        blocked.chmod(0o555)
        self.addCleanup(blocked.chmod, 0o755)
        self.server.requests.clear()
        for args in (["status", "--json"], ["install", "--version", "1.0.0", "--json"]):
            with self.subTest(args=args):
                result = machine.run(args)
                self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
                reply = json.loads(result.stdout)
                self.assert_failure_contract(reply)
                self.assertEqual(reply["code"], "installation_dir_not_writable")
                self.assertIn("can't write to ~/computer: permission denied", reply["line"])
                self.assertEqual(reply["nextStep"],
                    "Make it writable, then run the same install command again: chmod u+w ~/computer")
                self.assertNotIn("Run the same install command again", reply["line"])
                self.assertIn(reply["line"], result.stderr)
                self.assertEqual(runtime_offenders(result.stderr), [])
        self.assertEqual(sorted(p.name for p in blocked.iterdir()), [])
        self.assertEqual(self.server.requests, [])

    @unittest.skipIf(WINDOWS or os.geteuid() == 0, "Unix permissions; root bypasses them")
    def test_unwritable_lock_folder_is_found_up_front(self):
        # A lock folder a sudo run left behind: only the up-front check names
        # it (installation_dir_not_writable) without starting an operation;
        # past it, the operation fails on the lock instead.
        machine = self.machine()
        machine.json(["status"])
        claims = machine.state / "gate" / "upgrade.lock.claims"
        supervisors = machine.state / "scratch" / "supervisors"
        self.assertTrue(claims.is_dir())
        before = sorted(p.name for p in supervisors.iterdir())
        claims.chmod(0o555)
        self.addCleanup(claims.chmod, 0o755)
        for args in (["status", "--json"], ["install", "--version", "1.0.0", "--json"]):
            with self.subTest(args=args):
                result = machine.run(args)
                self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
                reply = json.loads(result.stdout)
                self.assert_failure_contract(reply)
                self.assertEqual(reply["code"], "installation_dir_not_writable")
                self.assertIn("can't write to ~/computer: permission denied (a folder inside it", reply["line"])
                self.assertEqual(reply["nextStep"],
                    "Make it writable, then run the same install command again: chmod -R u+w ~/computer")
                self.assertEqual(runtime_offenders(result.stderr), [])
        self.assertEqual(sorted(p.name for p in supervisors.iterdir()), before)

    def test_top_level_failure_preserves_a_private_bounded_diagnostic(self):
        machine = self.machine()
        for _ in range(18):
            result = machine.run(["--not-a-real-option"])
            self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
            self.assertEqual(runtime_offenders(result.stdout + result.stderr), [])
            self.assertNotIn("unknown option", result.stdout + result.stderr)
        diagnostics = sorted((machine.state / "diagnostics").glob("cli-*.json"))
        self.assertEqual(len(diagnostics), 16)
        records = [json.loads(path.read_text()) for path in diagnostics]
        self.assertTrue(all(record["formatVersion"] == 1 for record in records))
        self.assertTrue(all(record["kind"] == "top-level-error" for record in records))
        self.assertTrue(all(record["diagnostic"] == "unknown option" for record in records))
        if not WINDOWS:
            self.assertTrue(all(path.stat().st_mode & 0o777 == 0o600 for path in diagnostics))

    def test_worker_execute_failure_keeps_diagnostic_only_in_structured_output(self):
        machine = self.machine()
        gate = machine.state / "gate"
        gate.mkdir(parents=True)
        (gate / "upgrade.lock.claims").write_text("not a directory")
        result = machine.run(["install", "--version", "1.0.0", "--json"])
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        reply = json.loads(result.stdout)
        self.assert_failure_contract(reply)
        self.assertEqual(reply["code"], "install_failed")
        self.assertEqual(reply["diagnostic"], "directory is not a regular directory")
        self.assertNotIn(reply["diagnostic"], result.stderr)
        self.assertEqual(runtime_offenders(result.stderr), [])

    def test_entry_script_speaks_before_its_first_round_trip(self):
        # A silent terminal reads as a hang: the entry script must say what it
        # is doing before the checksum/download round trips, then again before
        # the binary download, and the installer must announce the release
        # resolution before it happens. All on stderr (stdout is the
        # installer's, including --json), and none of it names the installer.
        machine = self.machine()
        result = machine.run(["install", "--version", "1.0.0"], bootstrap=True)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        lines = [line for line in result.stderr.splitlines() if line.strip()]
        preparing = next(i for i, line in enumerate(lines) if "Preparing the Raft Computer installation" in line)
        downloading = next(i for i, line in enumerate(lines) if "Downloading the installation files" in line)
        checking = next(i for i, line in enumerate(lines) if "Checking the Raft Computer release" in line)
        bootstrap_transfer = "\n".join(lines[downloading:checking])
        self.assertEqual(preparing, 0, lines[:3])
        self.assertLess(preparing, downloading)
        self.assertLess(downloading, checking)
        # PowerShell's progress host is visible in an interactive console but
        # intentionally does not serialize into redirected stderr. Its source
        # contract is pinned separately; POSIX progress is observable here.
        if not WINDOWS:
            self.assertRegex(bootstrap_transfer, r"100(?:\.0)?%", bootstrap_transfer)
        self.assertIn("Downloading Raft Computer: 100%", result.stderr)
        self.assertIn("Downloading Raft Computer support file: 100%", result.stderr)
        self.assertNotIn("Preparing", result.stdout)
        self.assertNotIn("installer", (result.stdout + result.stderr).lower())

    @unittest.skipUnless(WINDOWS, "the architecture gate is the Windows entry script's contract")
    def test_entry_script_refuses_non_x64_windows(self):
        # The gate reads PROCESSOR_ARCHITEW6432 first (the real machine under
        # WOW64 / x64 emulation), then PROCESSOR_ARCHITECTURE, and only AMD64
        # may proceed. Present an ARM64 machine and require the refusal before
        # any download; CI runners are AMD64, so this branch never runs on its
        # own.
        machine = self.machine()
        for extra in ({"PROCESSOR_ARCHITEW6432": "ARM64", "PROCESSOR_ARCHITECTURE": "AMD64"},
                      {"PROCESSOR_ARCHITEW6432": "", "PROCESSOR_ARCHITECTURE": "ARM64"}):
            with self.subTest(extra=extra):
                requests_before = len(self.server.request_times)
                result = machine.run(["install", "--version", "1.0.0"], extra=extra, bootstrap=True)
                self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertIn("unsupported Windows architecture", result.stderr)
                self.assertEqual(len(self.server.request_times), requests_before, "refused machines must not download")
        self.assertFalse(machine.binary.exists())

    @unittest.skipIf(WINDOWS, "install.ps1 still downloads serially; concurrency is the POSIX entry script's contract")
    def test_entry_script_downloads_checksums_and_binary_concurrently(self):
        # The checksum list and the binary are independent fetches of one
        # frozen release. With the checksum response held for a while, the
        # binary request must still arrive during that hold: a serial entry
        # script would only ask for the binary after the checksums returned.
        self.server.slow_checksums = 1.5
        machine = self.machine()
        result = machine.run(["install", "--version", "1.0.0"], bootstrap=True)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        sums_at = next(t for path, t in self.server.request_times if "sha256sums" in path or path.endswith("SHA256SUMS"))
        binary_at = next(t for path, t in self.server.request_times if path.endswith(f"/releases/frozen-1/{TARGET}") and "?" not in path)
        self.assertLess(abs(binary_at - sums_at), 1.0, "binary was requested only after the checksums returned")
        self.assertEqual(machine.self_version(), "1.0.0")

    def test_entry_script_resumes_an_unresolved_operation_once(self):
        # The native installer is an internal detail. When an operation stops
        # part-way (exit 3), the entry script must resume it itself, once, in a
        # fresh process, so the user is never told to run the binary.
        # The release cannot be resolved for the first process's three runs.
        class Missing(dict):
            left = 3
            def __contains__(self, version):
                if version == "1.1.0" and self.left:
                    self.left -= 1
                    return False
                return dict.__contains__(self, version)
        machine = self.machine()
        machine.json(["install", "--version", "1.0.0"])
        machine.login_start()
        extra = self.leave_settlement(machine, "repair", "1.1.0")
        # Stop the service first: a repair that succeeds must not restart a
        # service the user stopped, so the entry script's retry never spawns a
        # long-lived child under the harness's captured pipes (on Windows that
        # child would inherit them and the capture would never return).
        machine.product(["stop"])
        manifests_before = sum(1 for path in self.server.requests if "1.1.0" in path)
        releases = self.server.releases
        self.addCleanup(setattr, self.server, "releases", releases)
        self.server.releases = Missing(releases)
        result = machine.run(["repair", "--version", "1.1.0"], bootstrap=True, extra=extra)
        self.assertEqual(self.server.releases.left, 0)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(machine.self_version(), "1.1.0")
        self.assertIsNone(machine.live())
        self.assertNotIn("installer", (result.stdout + result.stderr).lower())
        manifests_after = sum(1 for path in self.server.requests if "1.1.0" in path)
        self.assertGreaterEqual(manifests_after - manifests_before, 2, self.server.requests)

    def test_entry_script_resume_is_bounded_to_one_attempt(self):
        # A cause that does not clear must not loop: the first run ends 3, the
        # single resume ends 3 again, and the script reports 3.
        machine = self.machine()
        machine.json(["install", "--version", "1.0.0"])
        machine.login_start()
        extra = self.leave_settlement(machine, "repair", "9.9.9")
        machine.product(["stop"])
        result = machine.run(["repair", "--version", "9.9.9"], bootstrap=True, extra=extra)
        self.assertEqual(result.returncode, 3, result.stdout + result.stderr)
        self.assertNotIn("installer", (result.stdout + result.stderr).lower())
        self.assertEqual(machine.self_version(), "1.0.0")

    def test_feature_channel_and_bootstrap_freeze_cleanup(self):
        machine = self.machine()
        temp = machine.home / "downloads"
        temp.mkdir()
        result = machine.run(["--channel", "fixture-channel"], bootstrap=True,
            extra={"TMPDIR": str(temp), "TEMP": str(temp), "TMP": str(temp)})
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.server.channel_resolutions, 1)
        self.assertEqual(machine.self_version(), "1.6.0-fixture.1")
        self.assertFalse(list(temp.iterdir()), "bootstrap and self-probe temporary files must be cleaned")
        self.server.channel_resolutions = 0
        self.server.tamper_installer = True
        failed = self.machine()
        result = failed.run([], bootstrap=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(failed.binary.exists())
        self.server.channel_resolutions = 0
        self.server.tamper_installer = False
        self.server.missing_checksums = True
        result = failed.run([], bootstrap=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(failed.binary.exists())

    def test_bootstrap_rejects_a_mutable_redirect_and_preserves_status(self):
        machine = self.machine()
        self.server.mutable_redirect = True
        result = machine.run([], bootstrap=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(machine.binary.exists())
        self.assertEqual(self.server.channel_resolutions, 1)
        self.assertFalse(any("sha256sums" in path for path in self.server.requests))
        self.server.mutable_redirect = False
        self.server.channel_resolutions = 0
        result = machine.run(["status", "--json"], bootstrap=True)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(json.loads(result.stdout)["world"]["kind"], "fresh")
        self.assertFalse(machine.binary.exists())

    def assert_names_the_network_redirect(self, text, requested_path):
        # A company web filter answered for Hands (real report): the user is
        # told which request the network redirected, with the HTTP status and
        # the redirect target, both in full (product decision, artin
        # 2026-10-08: the exact URL identifies the filter), and which hosts
        # to allow; never a bare "run it again", which can only fail the
        # same way.
        requested = self.server.base + requested_path
        target = self.server.interception_url(requested_path)
        self.assertIn(f"he network redirected the request for {requested} (HTTP 302) to {target}; "
            "a company firewall or proxy may be blocking 127.0.0.1. "
            "Ask your network administrator to allow 127.0.0.1, cdn.hands.build and *.r2.cloudflarestorage.com, then run the same", text)

    def requested(self, prefix):
        return next(p for p in self.server.requests if p.startswith(prefix))

    INTERCEPTIONS = {"filter": "/proxycontrolwarn/httpwarning_3318.html", "signed": "/r2bucket/object"}

    def test_network_redirect_off_hands_is_named_before_any_download(self):
        for kind, path in self.INTERCEPTIONS.items():
            with self.subTest(kind=kind):
                self.server.intercepted = kind
                self.server.requests.clear()
                machine = self.machine()
                failed = machine.json(["install"], expected=1)
                self.assert_failure_contract(failed)
                self.assertEqual(failed["code"], "release_resolution_failed")
                check = self.requested("/public/v2/apps/raft-computer-cli/updates/check?")
                self.assert_names_the_network_redirect(failed["line"], check)
                self.assertEqual(failed["receipt"]["line"], failed["line"])
                self.assertNotIn("Run the same install command again", failed["line"])
                self.assertFalse(machine.binary.exists())
                # The release request is not followed onto the other host.
                self.assertFalse(any(path in p for p in self.server.requests), self.server.requests)
                plain = machine.run(["install"])
                self.assertEqual(plain.returncode, 1, plain.stdout + plain.stderr)
                self.assert_names_the_network_redirect(plain.stdout, check)
                self.assertEqual(runtime_offenders(plain.stdout + plain.stderr), [])

    def test_bootstrap_names_a_network_redirect_off_hands(self):
        for kind, path in self.INTERCEPTIONS.items():
            with self.subTest(kind=kind):
                self.server.intercepted = kind
                self.server.requests.clear()
                machine = self.machine()
                result = machine.run([], bootstrap=True)
                self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
                self.assert_names_the_network_redirect(result.stderr, "/dl/raft-computer-installer/main/" + TARGET)
                self.assertNotIn("invalid installation release redirect", result.stderr)
                self.assertFalse(machine.binary.exists())
                self.assertFalse(any("sha256sums" in p or path in p for p in self.server.requests), self.server.requests)

    @unittest.skipIf(WINDOWS, "install.sh is the POSIX entry script")
    def test_bootstrap_reports_transfer_failures_in_its_own_words(self):
        # curl reports some failures (a "[" in the URL: "bad range
        # specification") in its own words, before any network request. The
        # entry script prints its own message with the full URL instead, on
        # the Hands channel path and on the explicit static mirror path alike.
        host = self.server.base.split("://", 1)[1]
        bad = f"http://synthetic-user:synthetic-password@{host}/dl?token=synthetic-token["
        for name, url in (("RAFT_COMPUTER_INSTALLER_DL_BASE", bad + "/main/" + TARGET),
                          ("RAFT_COMPUTER_INSTALLER_RELEASE_BASE", bad + "/SHA256SUMS")):
            with self.subTest(base=name):
                machine = self.machine()
                result = machine.run([], extra={name: bad}, bootstrap=True)
                self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertIn("Could not start the installation:", result.stderr)
                self.assertIn(url, result.stderr)
                self.assertNotIn("curl:", result.stderr)
                self.assertNotIn("bad range", result.stderr)
                self.assertFalse(machine.binary.exists())

    @unittest.skipIf(WINDOWS, "install.sh is the POSIX entry script")
    def test_bootstrap_reports_the_binary_download_failure_when_checksums_succeed(self):
        # The checksum list downloads; only the installer binary is refused
        # (HTTP 403). The progress download runs in the background under
        # set -e: its curl status must still be captured and reported as an
        # HTTP error, not as an unreadable status file.
        self.server.refuse_installer_binary = True
        machine = self.machine()
        result = machine.run(["install", "--version", "1.0.0"], bootstrap=True)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("could not download the installation files from ", result.stderr)
        self.assertIn("the server returned an HTTP error", result.stderr)
        self.assertNotIn("exited with code", result.stderr)
        self.assertNotIn("cannot open", result.stderr)
        self.assertNotIn(".code", result.stderr)
        self.assertFalse(machine.binary.exists())

    def test_download_redirect_failure_names_the_requested_url(self):
        # Downloads legitimately redirect to signed object-storage URLs. When
        # one fails, the message names the Hands URL that was requested.
        self.server.download_redirect = True
        machine = self.machine()
        failed = machine.json(["install"], expected=1)
        self.assert_failure_contract(failed)
        self.assertRegex(failed["line"], r"Could not download Raft Computer( support file)? from "
            + re.escape(self.server.base + "/dl/raft-computer-cli/releases/") + r"[0-9a-f]+/" + re.escape(TARGET)
            + r"(\?kind=photon-wasm)?: the server returned HTTP 403")
        self.assertFalse(machine.binary.exists())
        boot = self.machine().run([], bootstrap=True)
        self.assertEqual(boot.returncode, 1, boot.stdout + boot.stderr)
        self.assertIn("could not download", boot.stderr)
        self.assertIn(self.server.base + "/dl/raft-computer-installer/releases/frozen-1/" + TARGET + "?kind=sha256sums", boot.stderr)
        if not WINDOWS:
            self.assertNotIn("curl:", boot.stderr)

    def run_pasted(self, script, form, extra):
        # The documented Windows command pastes the script into an
        # interactive session (irm ... | iex, or a script block). A sentinel
        # after it shows whether the user's session survived.
        source = f"(Get-Content -Raw -LiteralPath '{script}')"
        invoke = f"iex {source}" if form == "iex" else f"& ([scriptblock]::Create({source}))"
        command = invoke + "; Write-Output ('SESSION-SURVIVED ' + $LASTEXITCODE)"
        powershell = str(Path(os.environ["SystemRoot"]) / "System32/WindowsPowerShell/v1.0/powershell.exe")
        machine = self.machine()
        return subprocess.run([powershell, "-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", command],
            env=machine.env(extra), text=True, capture_output=True, timeout=180)

    @unittest.skipUnless(WINDOWS, "pasting into Windows PowerShell is the Windows entry script's contract")
    def test_pasted_windows_entry_script_keeps_the_session_open(self):
        self.server.intercepted = "filter"
        for form in ("iex", "scriptblock"):
            with self.subTest(form=form):
                result = self.run_pasted(DIST / "install.ps1", form, {})
                self.assertIn("the network redirected", result.stderr, result.stdout + result.stderr)
                self.assertIn("SESSION-SURVIVED 1", result.stdout, result.stdout + result.stderr)
        # Negative control in the same run: the old unconditional `exit`
        # ending closes the pasted session, and this check sees it.
        text = (DIST / "install.ps1").read_text(encoding="utf-8")
        ending = "if ($runAsFile) { exit $code }\n$global:LASTEXITCODE = $code\n"
        self.assertIn(ending, text.replace("\r\n", "\n"))
        planted = Path(self.machine().home) / "install-planted-exit.ps1"
        planted.write_text(text.replace("\r\n", "\n").replace(ending, "exit $code\n"), encoding="utf-8")
        for form in ("iex", "scriptblock"):
            with self.subTest(form=form, control="planted exit"):
                result = self.run_pasted(planted, form, {})
                self.assertIn("the network redirected", result.stderr, result.stdout + result.stderr)
                self.assertNotIn("SESSION-SURVIVED", result.stdout)
        # Run as a file, the code is still the process exit code.
        result = self.machine().run([], bootstrap=True)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)

    def test_release_resolution_failure_says_why(self):
        self.server.html_authority = True
        machine = self.machine()
        failed = machine.json(["install"], expected=1)
        self.assert_failure_contract(failed)
        self.assertEqual(failed["code"], "release_resolution_failed")
        self.assertIn("returned an HTML page instead of the release document", failed["line"])
        self.assertIn(self.server.base + "/public/v2/apps/raft-computer-cli/updates/check?product_type=cli-binary&", failed["line"])
        self.assertIn("&channel=main returned an HTML page", failed["line"])
        self.assertTrue(failed["line"].endswith("Run the same install command again."), failed["line"])
        self.server.html_authority = False
        missing = machine.json(["install", "--version", "9.9.9"], expected=1)
        self.assert_failure_contract(missing)
        self.assertIn("&version=9.9.9 returned HTTP 404", missing["line"])

    def test_download_failure_says_why(self):
        # Bytes that do not match the release (a filter's HTML page, a cut
        # transfer) are named with the download URL, not a bare retry line.
        self.server.authority_lies.add("1.1.0")
        machine = self.machine()
        failed = machine.json(["install"], expected=1)
        self.assert_failure_contract(failed)
        self.assertIn("Could not download Raft Computer from " + self.server.base + "/dl/raft-computer-cli/releases/", failed["line"])
        self.assertIn("does not match the published release", failed["line"])
        self.assertIn("company firewall or proxy", failed["line"])
        self.assertTrue(failed["line"].endswith("Nothing was changed. Run the same install command again."), failed["line"])
        self.assertEqual(runtime_offenders(failed["line"]), [])
        self.assertFalse(machine.binary.exists())

    def test_upgrade_download_failure_changes_nothing_and_the_retry_upgrades(self):
        # #proj-raft-computer:#49 (c3353daa): K's own candidate download
        # failed before the handover and left its operation open, so the
        # upgrade was reported unresolved although nothing had changed. The
        # installer now downloads the candidate before K runs, and names a
        # failed download download_failed.
        machine = self.machine()
        machine.json(["install", "--version", "1.0.0"])
        self.server.authority_lies.add("1.1.0")
        failed = machine.json(["upgrade", "--version", "1.1.0"], expected=1)
        self.assert_failure_contract(failed)
        self.assertEqual(failed["receipt"]["outcome"], "failed")
        self.assertEqual(failed["code"], "download_failed")
        self.assertIn("Could not download Raft Computer from " + self.server.base + "/dl/raft-computer-cli/releases/", failed["line"])
        self.assertIn("does not match the published release", failed["line"])
        self.assertTrue(failed["line"].endswith("Nothing was changed. Run the same install command again."), failed["line"])
        operation_path = machine.k / "operation.json"
        if operation_path.exists():
            # No K operation is left open.
            self.assertIsNotNone(json.loads(operation_path.read_text())["outcome"])
        self.assertEqual(machine.self_version(), "1.0.0")
        self.assertEqual(machine.json(["status"])["exitCode"], 0)
        self.server.authority_lies.discard("1.1.0")
        upgraded = machine.json(["upgrade", "--version", "1.1.0"])
        self.assertEqual(upgraded["receipt"]["outcome"], "promoted")
        self.assertEqual(machine.self_version(), "1.1.0")

    def test_invalid_channel_is_rejected_without_release_downloads(self):
        machine = self.machine()
        result = machine.run(["install", "--channel", "../outside"])
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(machine.binary.exists())
        self.assertFalse(self.server.requests)

    def test_static_bootstrap_without_node_on_path(self):
        machine = self.machine()
        if WINDOWS:
            search = str(Path(os.environ["SystemRoot"]) / "System32/WindowsPowerShell/v1.0")
        else:
            tools = machine.home / "bootstrap-tools"
            tools.mkdir()
            for name in ("curl", "mktemp", "uname", "awk", "sha256sum", "shasum", "sed", "tr", "tail", "rm", "chmod"):
                executable = shutil.which(name)
                if executable:
                    (tools / name).symlink_to(executable)
            search = str(tools)
        result = machine.run(["--version", "1.0.0"], bootstrap=True,
            extra={"PATH": search, "RAFT_COMPUTER_INSTALLER_RELEASE_BASE": self.server.base + "/installer"})
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(machine.self_version(), "1.0.0")

    def test_bootstrap_forwards_version_pin_env(self):
        # The released desktop/web install commands pin via RAFT_COMPUTER_VERSION.
        machine = self.machine()
        result = machine.run([], bootstrap=True,
            extra={"RAFT_COMPUTER_VERSION": "1.0.0", "RAFT_COMPUTER_INSTALLER_RELEASE_BASE": self.server.base + "/installer"})
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(machine.self_version(), "1.0.0")

    @unittest.skipIf(WINDOWS, "install.sh is the POSIX entry script")
    def test_bootstrap_setup_runs_installed_setup_after_install(self):
        # The connect dialog's one command: install, then setup with the
        # installed binary (no reliance on the new PATH entry).
        machine = self.machine()
        extra = {"RAFT_COMPUTER_INSTALLER_RELEASE_BASE": self.server.base + "/installer"}
        result = machine.run(["--version", "1.0.0", "--setup", "/my-server"], bootstrap=True, extra=extra)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(machine.self_version(), "1.0.0")
        self.assertEqual((machine.home / "fixture-setup").read_text(), "/my-server")
        # Everything after --setup is setup's, quoted verbatim; install options
        # go before it and the flag never reaches the native installer.
        other = self.machine()
        result = other.run(["--version", "1.0.0", "--setup", "/other server", "--machine", "it's-$(x)"], bootstrap=True, extra=extra)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual((other.home / "fixture-setup").read_text(), "/other server --machine it's-$(x)")
        # Without the flag nothing runs setup.
        plain = self.machine()
        result = plain.run(["--version", "1.0.0"], bootstrap=True, extra=extra)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertFalse((plain.home / "fixture-setup").exists())

    @unittest.skipIf(WINDOWS, "install.sh is the POSIX entry script")
    def test_bootstrap_setup_connects_with_the_installed_version_when_the_upgrade_does_not_complete(self):
        # The connect dialog's command on a machine that already runs Raft
        # Computer for another server: the upgrade rolls back (1.2.0 cannot
        # start), but the command is for connecting, so setup still runs with
        # the version that is installed, and the command succeeds.
        extra = {"RAFT_COMPUTER_INSTALLER_RELEASE_BASE": self.server.base + "/installer"}
        machine = self.machine()
        machine.json(["install", "--version", "1.0.0"])
        machine.login_start()
        result = machine.run(["--version", "1.2.0", "--setup", "/my-server"], bootstrap=True, extra=extra)
        output = result.stdout + result.stderr
        self.assertEqual(result.returncode, 0, output)
        self.assertIn("==> Connecting with the Raft Computer already on this machine", output)
        self.assertEqual(machine.live()["version"], "1.0.0")
        self.assertEqual((machine.home / "fixture-setup").read_text(), "/my-server")
        # Setup runs exactly when a working Raft Computer is left installed; a
        # first install that leaves none keeps the installer's failure.
        fresh = self.machine()
        result = fresh.run(["--version", "1.2.0", "--setup", "/my-server"], bootstrap=True, extra=extra)
        works = fresh.binary.exists() and subprocess.run(
            [str(fresh.binary), "--version"], env=fresh.env(extra), capture_output=True, timeout=60).returncode == 0
        self.assertEqual((fresh.home / "fixture-setup").exists(), works, result.stdout + result.stderr)
        self.assertEqual(result.returncode == 0, works, result.stdout + result.stderr)

    @unittest.skipUnless(WINDOWS, "install.ps1 is the Windows entry script")
    def test_windows_entry_script_setup_connects_with_the_installed_version_when_the_upgrade_does_not_complete(self):
        # install.ps1's twin of the install.sh test above.
        extra = {"RAFT_COMPUTER_INSTALLER_RELEASE_BASE": self.server.base + "/installer"}
        machine = self.machine()
        machine.json(["install", "--version", "1.0.0"])
        machine.login_start()
        # The rollback restarts the 1.0.0 service, which would inherit captured
        # pipes and keep the capture from ever returning; capture to a file.
        with tempfile.TemporaryFile("w+") as log:
            result = subprocess.run(machine.command(["--version", "1.2.0", "--setup", "/my-server"], bootstrap=True),
                env=machine.env(extra), text=True, stdout=log, stderr=subprocess.STDOUT, timeout=180)
            log.seek(0)
            output = log.read()
        self.assertEqual(result.returncode, 0, output)
        self.assertIn("==> Connecting with the Raft Computer already on this machine", output)
        self.assertEqual(machine.live()["version"], "1.0.0")
        self.assertEqual((machine.home / "fixture-setup").read_text(), "/my-server")
        fresh = self.machine()
        result = fresh.run(["--version", "1.2.0", "--setup", "/my-server"], bootstrap=True, extra=extra)
        works = fresh.binary.exists() and subprocess.run(
            [str(fresh.binary), "--version"], env=fresh.env(extra), capture_output=True, timeout=60).returncode == 0
        self.assertEqual((fresh.home / "fixture-setup").exists(), works, result.stdout + result.stderr)
        self.assertEqual(result.returncode == 0, works, result.stdout + result.stderr)

    @unittest.skipUnless(WINDOWS, "install.ps1 is the Windows entry script")
    def test_windows_entry_script_quotes_arguments_as_windows_parses_them(self):
        # With no console, install.ps1 starts the installer and raft-computer
        # through Process.Start, building one command line with QuoteArg. Each
        # argument must come back whole from CommandLineToArgvW, the parser
        # the native executables use. (No CI runner here lacks a console, so
        # the no-console path itself is checked on a TestBed machine.)
        import base64
        import ctypes
        from ctypes import wintypes
        text = (DIST / "install.ps1").read_text(encoding="utf-8")
        function = re.search(r"^  function QuoteArg\(.*?^  \}$", text, re.S | re.M)
        self.assertIsNotNone(function)
        cases = ["plain", "", "m  1", "two words", 'x \\"y', 'say "hi"', "C:\\Program Files\\Raft\\",
                 "trailing\\", "a\\\\b", '"', "\\\\server\\share", "--machine=it's-$(x)"]
        # A variable, so Windows PowerShell enumerates the parsed array.
        script = function.group(0) + "\n$cases = $env:QUOTE_CASES | ConvertFrom-Json\n($cases | ForEach-Object { QuoteArg $_ }) -join ' '"
        powershell = str(Path(os.environ["SystemRoot"]) / "System32/WindowsPowerShell/v1.0/powershell.exe")
        encoded = base64.b64encode(script.encode("utf-16-le")).decode("ascii")
        result = subprocess.run([powershell, "-NoProfile", "-ExecutionPolicy", "Bypass", "-EncodedCommand", encoded],
            env={**os.environ, "QUOTE_CASES": json.dumps(cases)}, text=True, capture_output=True, timeout=60)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        command_line = "installer.exe " + result.stdout.rstrip("\r\n")
        parse = ctypes.windll.shell32.CommandLineToArgvW
        parse.argtypes = [wintypes.LPCWSTR, ctypes.POINTER(ctypes.c_int)]
        parse.restype = ctypes.POINTER(wintypes.LPWSTR)
        count = ctypes.c_int()
        argv = parse(command_line, ctypes.byref(count))
        try:
            parsed = [argv[index] for index in range(1, count.value)]
        finally:
            ctypes.windll.kernel32.LocalFree(argv)
        self.assertEqual(parsed, cases, command_line)

    @unittest.skipUnless(WINDOWS, "install.ps1 is the Windows entry script")
    def test_windows_entry_script_setup_by_argument_and_by_env(self):
        extra = {"RAFT_COMPUTER_INSTALLER_RELEASE_BASE": self.server.base + "/installer"}
        # Run as a file: everything after --setup goes to setup.
        machine = self.machine()
        result = machine.run(["--version", "1.0.0", "--setup", "/my-server", "--machine", "m1"], bootstrap=True, extra=extra)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual((machine.home / "fixture-setup").read_text(), "/my-server --machine m1")
        # Pasted (irm | iex cannot pass arguments): $env:RAFT_COMPUTER_SETUP,
        # cleared afterwards so a later plain install does not run setup.
        source = f"(Get-Content -Raw -LiteralPath '{DIST / 'install.ps1'}')"
        command = ("$env:RAFT_COMPUTER_VERSION = '1.0.0'; $env:RAFT_COMPUTER_SETUP = '/env-server'; "
                   f"iex {source}; Write-Output ('SETUP-ENV-AFTER [' + $env:RAFT_COMPUTER_SETUP + '] ' + $LASTEXITCODE)")
        powershell = str(Path(os.environ["SystemRoot"]) / "System32/WindowsPowerShell/v1.0/powershell.exe")
        pasted = self.machine()
        result = subprocess.run([powershell, "-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", command],
            env=pasted.env(extra), text=True, capture_output=True, timeout=180)
        self.assertIn("SETUP-ENV-AFTER [] 0", result.stdout, result.stdout + result.stderr)
        self.assertEqual((pasted.home / "fixture-setup").read_text(), "/env-server")
        # Misuse is refused before anything is installed.
        bad = self.machine()
        result = bad.run(["--json", "--setup", "/s"], bootstrap=True, extra=extra)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("cannot be combined with --json", result.stderr)
        self.assertFalse(bad.binary.exists())

    @unittest.skipUnless(WINDOWS, "install.ps1 is the Windows entry script")
    def test_windows_entry_script_finishes_when_the_session_captures_messages(self):
        # PowerShell ISE, or 2> around the pasted command: the session turns
        # each native stderr line into an error record, and the first progress
        # line must not end the script before the installation is done.
        extra = {"RAFT_COMPUTER_INSTALLER_RELEASE_BASE": self.server.base + "/installer"}
        machine = self.machine()
        log = machine.home / "captured.txt"
        source = f"(Get-Content -Raw -LiteralPath '{DIST / 'install.ps1'}')"
        command = (f"& ([scriptblock]::Create({source})) --version 1.0.0 --setup /my-server 2> '{log}'; "
                   "Write-Output ('CAPTURED-RUN ' + $LASTEXITCODE)")
        powershell = str(Path(os.environ["SystemRoot"]) / "System32/WindowsPowerShell/v1.0/powershell.exe")
        result = subprocess.run([powershell, "-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", command],
            env=machine.env(extra), text=True, capture_output=True, timeout=180)
        self.assertIn("CAPTURED-RUN 0", result.stdout, result.stdout + result.stderr)
        self.assertEqual(machine.self_version(), "1.0.0")
        self.assertEqual((machine.home / "fixture-setup").read_text(), "/my-server")

    @unittest.skipUnless(WINDOWS, "a pasted install updating its own session is the Windows entry script's contract")
    def test_pasted_windows_install_puts_raft_computer_on_this_session_path(self):
        # GitHub's Windows job is a disposable account; elsewhere the real
        # user's registry Path stays untouched.
        if os.environ.get("GITHUB_ACTIONS") != "true":
            self.skipTest("Windows user PATH mutation is exercised only in the disposable CI account")
        machine = self.machine()
        machine.install_dir = machine.home / ".local/bin"
        machine.install_dir.mkdir(parents=True)
        powershell = str(Path(os.environ["SystemRoot"]) / "System32/WindowsPowerShell/v1.0/powershell.exe")
        old = subprocess.check_output([powershell, "-NoProfile", "-Command", "[Environment]::GetEnvironmentVariable('Path','User')"], text=True).strip()
        try:
            source = f"(Get-Content -Raw -LiteralPath '{DIST / 'install.ps1'}')"
            command = ("$env:RAFT_COMPUTER_VERSION = '1.0.0'; "
                       f"iex {source}; "
                       "Write-Output ('SESSION-FINDS [' + [bool](Get-Command raft-computer -ErrorAction SilentlyContinue) + '] '"
                       " + [bool]$env:RAFT_COMPUTER_SESSION_PATH)")
            extra = {"RAFT_COMPUTER_INSTALLER_RELEASE_BASE": self.server.base + "/installer", "RAFT_COMPUTER_NO_MODIFY_PATH": "0"}
            result = subprocess.run([powershell, "-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", command],
                env=machine.env(extra), text=True, capture_output=True, timeout=180)
            output = result.stdout + result.stderr
            self.assertIn("SESSION-FINDS [True] False", result.stdout, output)
            self.assertIn("==> Current PowerShell session: raft-computer", output)
            self.assertIn("==> Future PowerShell windows: open a new PowerShell window and run: raft-computer", output)
            self.assertRegex(output, r"==> PATH (updated|is already configured) for future PowerShell sessions\.")
            self.assertIn("Raft Computer 1.0.0 installed successfully.", output)
        finally:
            subprocess.run([powershell, "-NoProfile", "-Command", "[Environment]::SetEnvironmentVariable('Path',$env:RCI_RESTORE_PATH,'User')"],
                env={**os.environ, "RCI_RESTORE_PATH": old}, check=True)

    @unittest.skipIf(WINDOWS, "install.sh is the POSIX entry script")
    def test_bootstrap_setup_rejects_bad_use_before_installing(self):
        extra = {"RAFT_COMPUTER_INSTALLER_RELEASE_BASE": self.server.base + "/installer"}
        for args, said in ((["--setup"], "--setup needs a server"),
                           (["--version", "1.0.0", "--setup"], "--setup needs a server"),
                           (["--json", "--setup", "/s"], "cannot be combined with --json"),
                           (["status", "--setup", "/s"], "works only with install")):
            machine = self.machine()
            result = machine.run(args, bootstrap=True, extra=extra)
            self.assertEqual(result.returncode, 1, args)
            self.assertIn(said, result.stderr, args)
            self.assertFalse(machine.binary.exists(), args)

    def test_bootstrap_explicit_version_beats_pin_env(self):
        machine = self.machine()
        result = machine.run(["--version", "1.1.0"], bootstrap=True,
            extra={"RAFT_COMPUTER_VERSION": "1.0.0", "RAFT_COMPUTER_INSTALLER_RELEASE_BASE": self.server.base + "/installer"})
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(machine.self_version(), "1.1.0")

    def test_proxy_and_no_proxy_cover_authority_manifest_and_bytes(self):
        machine = self.machine()
        proxy = self.server.proxy()
        fake_origin = "http://release.fixture.invalid"
        extra = {"HTTP_PROXY": proxy, "http_proxy": proxy, "HTTPS_PROXY": proxy, "NO_PROXY": "", "no_proxy": "",
            "RAFT_COMPUTER_HANDS_ORIGIN": fake_origin, "RAFT_COMPUTER_RELEASE_BASE": fake_origin + "/computer"}
        machine.json(["install"], extra=extra)
        forwarded = [path for path in self.server.requests if path.startswith(fake_origin)]
        self.assertTrue(any("/updates/check?" in path for path in forwarded))
        self.assertFalse(any("manifest.json" in path for path in self.server.requests))
        self.assertTrue(any("/dl/raft-computer-cli/releases/" in path for path in forwarded))
        bypass = self.machine()
        bypass.json(["install"], extra={"HTTP_PROXY": "http://127.0.0.1:9", "http_proxy": "http://127.0.0.1:9", "NO_PROXY": "127.0.0.1", "no_proxy": "127.0.0.1"})
        broken = self.machine()
        broken.json(["install"], expected=1, extra={**extra, "HTTP_PROXY": "http://127.0.0.1:9", "http_proxy": "http://127.0.0.1:9"})
        self.assertFalse(broken.binary.exists())

    def test_orphaned_waiting_caller_does_not_block_recovery(self):
        self.new_caller_recovery(check_live=True)

    def test_exited_waiting_caller_allows_persisted_recovery_rebind(self):
        self.new_caller_recovery(check_live=False)

    def test_standalone_recovery_cleans_orphaned_waiter(self):
        self.new_caller_recovery(check_live=True, standalone=True)

    def new_caller_recovery(self, check_live, standalone=False):
        machine = self.machine()
        machine.json(["install", "--version", "1.0.0"])
        effect = machine.home / "caller-effect.gate"
        caller_exit = machine.home / "caller-exit.gate"
        shared = {"RAFT_COMPUTER_OPERATION_ID": "caller-recovery",
            "RCI_FIXTURE_INSTALLER": str(self.server.installer),
            "RAFT_COMPUTER_INSTALLER_CALLER": "waiting-cli-v1"}
        first_env = machine.env({**shared, "RCI_FIXTURE_CALLER_EXIT_GATE": str(caller_exit),
            "RCI_FIXTURE_PUBLISHED_GATE": str(effect),
            "RCI_FIXTURE_PUBLISHED_PATH": str(machine.binary), "RCI_FIXTURE_PUBLISHED_VERSION": "1.1.0"})
        command = [str(machine.binary), "upgrade", "--version", "1.1.0", "--json"]
        original = subprocess.Popen(command, env=first_env, text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        def kill(pid):
            if WINDOWS:
                subprocess.run(["taskkill", "/PID", str(pid), "/F"], check=True, capture_output=True)
            else:
                os.kill(pid, signal.SIGKILL)
        try:
            wait_for(effect.exists)
            worker = json.loads((machine.state / "gate/upgrade.lock").read_text())["pid"]
            launcher = json.loads((machine.home / "fixture-waiting-installer.json").read_text())["pid"]
            self.assertNotIn(worker, (original.pid, os.getpid()))
            self.assertNotIn(launcher, (original.pid, os.getpid()))
            # A live installer, unlike an orphaned CLI, still owns the gate.
            if check_live:
                state_before = (machine.state / "product-state.json").read_bytes()
                busy = subprocess.run(command, env=machine.env(shared), text=True, capture_output=True, timeout=30)
                self.assertEqual(busy.returncode, 2, busy.stdout + busy.stderr)
                self.assertIsNone(original.poll())
                self.assertEqual((machine.state / "product-state.json").read_bytes(), state_before)
            kill(launcher)  # prevent automatic worker replacement
            kill(worker)
            if not standalone:
                effect.with_suffix(".release").touch()
            wait_for(caller_exit.exists)
            self.assertIsNone(original.poll(), "the original attested caller must still be alive")
            state_path = machine.state / "product-state.json"
            before = state_path.read_bytes()
            if not check_live:
                caller_exit.with_suffix(".release").touch()
                original.communicate(timeout=20)
            recovery_command = [str(self.server.installer), "recover", "--json"] if standalone else command
            recovery_env = {} if standalone else shared
            successor = subprocess.Popen(recovery_command, env=machine.env(recovery_env), text=True,
                stdout=subprocess.PIPE, stderr=subprocess.PIPE)
            if standalone:
                # Keep the previous controller inside self_report while the
                # new worker acquires the gate. Rebinding must wait for it.
                def successor_owns_gate():
                    try:
                        return json.loads((machine.state / "gate/upgrade.lock").read_text())["pid"] != worker
                    except FileNotFoundError:
                        return False
                wait_for(successor_owns_gate)
                time.sleep(0.5)
                self.assertIsNone(successor.poll())
                self.assertIsNone(original.poll(), "controller fence must precede orphan cleanup")
                self.assertEqual(json.loads(state_path.read_text())["waitingCaller"]["pid"], original.pid)
                effect.with_suffix(".release").touch()
            stdout, stderr = successor.communicate(timeout=120)
            self.assertEqual(successor.returncode, 0 if standalone else 1, stdout + stderr)
            if not standalone:
                self.assertEqual(json.loads(stdout)["receipt"]["outcome"], "rolled-back")
            if check_live:
                original.communicate(timeout=20)
                self.assertNotEqual(original.returncode, 0, "the orphaned waiter is not preserved")
            rebound = json.loads(state_path.read_text())["waitingCaller"]
            if standalone:
                self.assertIsNone(rebound)
            else:
                self.assertEqual(rebound["pid"], successor.pid, "recovery must persist its newly attested caller")
                self.assertNotEqual(rebound["created"], json.loads(before)["waitingCaller"]["created"])
            self.assertEqual(machine.self_version(), "1.0.0")
            self.assertIsNone(machine.live())
        finally:
            effect.with_suffix(".release").touch()
            caller_exit.with_suffix(".release").touch()
            if original.poll() is None:
                original.kill()
            original.communicate(timeout=20)

    def test_worker_kill_recovers_warm_and_cold_handover(self):
        for running in (False, True):
            with self.subTest(running=running):
                machine = self.machine()
                machine.json(["install", "--version", "1.0.0"])
                if running:
                    machine.login_start()
                gate = machine.home / "effect.gate"
                extra = {"RAFT_COMPUTER_OPERATION_ID": "interrupted",
                    "RCI_FIXTURE_INSTALLER": str(self.server.installer),
                    "RAFT_COMPUTER_INSTALLER_CALLER": "waiting-cli-v1"}
                if running:
                    extra["RCI_FIXTURE_STOP_GATE"] = str(gate)
                else:
                    extra.update(RCI_FIXTURE_PUBLISHED_GATE=str(gate), RCI_FIXTURE_PUBLISHED_PATH=str(machine.binary), RCI_FIXTURE_PUBLISHED_VERSION="1.1.0")
                parent = subprocess.Popen([str(machine.binary), "upgrade", "--version", "1.1.0", "--json"],
                    env=machine.env(extra), stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
                try:
                    wait_for(gate.exists)
                    if not running:
                        operation = json.loads((machine.k / "operation.json").read_text())
                        self.assertEqual(operation["targetVersion"], "1.1.0")
                        self.assertIsNone(operation["outcome"])
                        self.assertEqual(machine.binary.read_bytes(), self.server.releases["1.1.0"])
                    owner = json.loads((machine.state / "gate/upgrade.lock").read_text())["pid"]
                    self.assertNotIn(owner, (os.getpid(), parent.pid, 0, 1))
                    busy = machine.run(["status"])
                    self.assertEqual(busy.returncode, 2, busy.stdout + busy.stderr)
                    if WINDOWS:
                        subprocess.run(["taskkill", "/PID", str(owner), "/F"], check=True, capture_output=True)
                    else:
                        os.kill(owner, signal.SIGKILL)
                    gate.with_suffix(".release").touch()
                    stdout, stderr = parent.communicate(timeout=150)
                    self.assertEqual(parent.returncode, 1, stdout + stderr)
                    self.assertEqual(json.loads(stdout)["receipt"]["outcome"], "rolled-back")
                    self.assertEqual(machine.self_version(), "1.0.0")
                    self.assertEqual(machine.live() is not None, running)
                finally:
                    gate.with_suffix(".release").touch()
                    if parent.poll() is None:
                        parent.kill()
                        parent.communicate(timeout=10)

    def test_an_upgrade_whose_stop_helper_is_lost_recovers_by_itself(self):
        # The helper that runs `raft-computer stop` ends without its completion
        # record (#proj-raft-computer:#280). `stop` outlives it (it could still
        # stop a restarted service), or has already stopped the service, or the
        # first run is lost with the helper and leaves no receipt of its own.
        for finished, worker_lost in ((False, False), (True, False), (False, True)):
            with self.subTest(stop_finished=finished, worker_lost=worker_lost):
                machine = self.machine()
                machine.json(["install", "--version", "1.0.0"])
                machine.product(["login"])
                subprocess.run([str(machine.binary), "start"], check=True, timeout=20,
                    env=machine.env({"RCI_FIXTURE_INSTALLER": str(self.server.installer)}))
                before = wait_for(machine.live)
                gate = machine.home / "stop.gate"
                exchange(machine.home, "upgrade", id="lost-helper", env={"RCI_FIXTURE_STOP_GATE": str(gate)})
                wait_for(gate.exists, timeout=40)
                stop = json.loads(gate.read_text())["pid"]
                record, = (machine.state / "commands").glob("*.json")
                helper = json.loads(record.read_text())["helper"]["pid"]
                self.assertNotIn(helper, (stop, os.getpid(), 0, 1))
                if finished:
                    # Its service is gone before the helper is, and the helper
                    # is still waiting for `stop`, which waits at the gate.
                    exchange(machine.home, "stop")
                    wait_for(lambda: machine.live() is None)
                killed = [helper]
                if worker_lost:
                    # The worker first: it would answer for a lost helper.
                    killed.insert(0, json.loads((machine.state / "gate/upgrade.lock").read_text())["pid"])
                    # And a controller that was killed while it wrote its record.
                    ended = subprocess.Popen([sys.executable, "-c", ""])
                    ended.wait()
                    (machine.k / "controllers" / f"{ended.pid}-empty.json").touch()
                # The lost command's lock stays behind and refuses `start`.
                refused = machine.home / "fixture-refused-starts"
                refused.write_text("..")
                for pid in killed:
                    if WINDOWS:
                        subprocess.run(["taskkill", "/PID", str(pid), "/F"], check=True, capture_output=True)
                    else:
                        os.kill(pid, signal.SIGKILL)
                # Recovery ends the lost `stop`, then runs its own, which finds
                # the gate open.
                wait_for(lambda: stop not in {pid for pid, _ in process_table()}, timeout=30)
                gate.with_suffix(".release").touch()
                path = machine.state / "receipts" / (sha(b"lost-helper") + ".json")
                def outcome():
                    receipt = json.loads(path.read_text()) if path.exists() else {}
                    return receipt if receipt.get("exitCode", 3) != 3 else None
                receipt = wait_for(outcome, timeout=60)
                self.assertEqual(receipt["outcome"], "rolled-back")
                self.assertEqual(refused.read_text(), "")
                diagnostic = receipt["detail"]["diagnostic"]
                self.assertIn("command was lost", diagnostic)
                self.assertEqual("; first run: ended without an answer (" in diagnostic, worker_lost, diagnostic)
                live = wait_for(machine.live)
                self.assertEqual(live["version"], "1.0.0")
                self.assertNotEqual(live["generation"], before["generation"])
                self.assertIn("commands-", receipt["detail"]["commandQuarantine"])
                self.assertEqual(list((machine.state / "commands").glob("*.json")), [])
                self.assertEqual(machine.json(["upgrade", "--version", "1.1.0"])["receipt"]["outcome"], "promoted")
                self.assertEqual(machine.live()["version"], "1.1.0")

    def upgrade_waiting_in_stop(self):
        # A running 1.0.0 whose upgrade to 1.1.0 waits inside `stop`.
        machine = self.machine()
        machine.json(["install", "--version", "1.0.0"])
        machine.product(["login"])
        subprocess.run([str(machine.binary), "start"], check=True, timeout=20,
            env=machine.env({"RCI_FIXTURE_INSTALLER": str(self.server.installer)}))
        wait_for(machine.live)
        gate = machine.home / "stop.gate"
        exchange(machine.home, "upgrade", id="left-down", env={"RCI_FIXTURE_STOP_GATE": str(gate)})
        wait_for(gate.exists, timeout=40)
        return machine, gate

    def lose_stop_helper(self, machine, gate):
        # Kills the helper that ran `stop`; no `start` succeeds from here on.
        record, = (machine.state / "commands").glob("*.json")
        helper = json.loads(record.read_text())["helper"]["pid"]
        self.assertNotIn(helper, (os.getpid(), 0, 1))
        (machine.home / "fixture-login").unlink()
        if WINDOWS:
            subprocess.run(["taskkill", "/PID", str(helper), "/F"], check=True, capture_output=True)
        else:
            os.kill(helper, signal.SIGKILL)
        gate.with_suffix(".release").touch()

    def test_a_repair_that_leaves_the_computer_down_says_so(self):
        # The recovery of the same request stopped the Computer and could not
        # start it again; then the repair's download fails.
        machine, gate = self.upgrade_waiting_in_stop()
        self.lose_stop_helper(machine, gate)
        path = machine.state / "receipts" / (sha(b"left-down") + ".json")
        wait_for(lambda: path.exists() and machine.live() is None, timeout=60)
        # Without what the first request downloaded: the repair would use it.
        for ahead in ("prefetch", "sidecars/1.1.0"):
            shutil.rmtree(machine.state / ahead, ignore_errors=True)
        self.server.download_redirect = True
        self.addCleanup(setattr, self.server, "download_redirect", False)
        # Busy (exit 2) until the first request has given up.
        def answered():
            result = machine.run(["upgrade", "--version", "1.1.0", "--json"])
            return json.loads(result.stdout) if result.returncode != 2 else None
        failed = wait_for(answered, timeout=90)
        self.assertEqual(failed["code"], "download_failed", failed)
        for text in (failed["reason"], failed["line"]):
            self.assertIn("Raft Computer was not running when this finished.", text)
            self.assertNotIn("Nothing was changed", text)
        self.assertIn("Run `raft-computer start`.", failed["line"])
        self.assertIsNone(machine.live())

    def test_attended_install_does_not_login_start_or_print_a_setup_hint(self):
        machine = self.machine()
        environment = machine.env({"CI": "", "RAFT_COMPUTER_NON_INTERACTIVE": "0"})
        command = machine.command(["install", "--version", "1.0.0", "--yes"])
        if WINDOWS:
            child = subprocess.run(command, env=environment, creationflags=subprocess.CREATE_NEW_CONSOLE,
                capture_output=True, text=True, timeout=120)
            self.assertEqual(child.returncode, 0, child.stdout + child.stderr)
        else:
            import pty
            pid, terminal = pty.fork()
            if pid == 0:
                os.execve(command[0], command, environment)
            captured = bytearray()
            deadline = time.monotonic() + 120
            try:
                while time.monotonic() < deadline:
                    if select.select([terminal], [], [], 0.1)[0]:
                        try:
                            data = os.read(terminal, 8192)
                        except OSError:
                            break
                        if not data:
                            break
                        captured.extend(data)
                else:
                    os.kill(pid, signal.SIGKILL)
                    self.fail("attended native installer timed out")
                _, status = os.waitpid(pid, 0)
                self.assertEqual(os.waitstatus_to_exitcode(status), 0, captured.decode(errors="replace"))
            finally:
                os.close(terminal)
        output = (child.stdout + child.stderr) if WINDOWS else captured.decode(errors="replace")
        self.assertIsNone(machine.live())
        self.assertFalse((machine.home / "fixture-login").exists())
        self.assertNotIn("Next:", output)
        self.assertNotIn("raft-computer login", output)
        self.assertNotIn("raft-computer setup", output)

    def answer_at_a_terminal(self, machine, args, answer, extra=None):
        # Types `answer` at each question; returns the exit code and the output.
        import pty
        environment = machine.env({"CI": "", "RAFT_COMPUTER_NON_INTERACTIVE": "0", **(extra or {})})
        command = machine.command(args)
        pid, terminal = pty.fork()
        if pid == 0:
            os.execve(command[0], command, environment)
        captured, answered = bytearray(), 0
        deadline = time.monotonic() + 120
        try:
            while time.monotonic() < deadline:
                if select.select([terminal], [], [], 0.1)[0]:
                    try:
                        data = os.read(terminal, 8192)
                    except OSError:
                        break
                    if not data:
                        break
                    captured.extend(data)
                    if captured.count(b"[y/N] ") > answered:
                        answered += 1
                        os.write(terminal, answer)
            else:
                os.kill(pid, signal.SIGKILL)
                self.fail("attended run timed out: " + captured.decode(errors="replace"))
            _, status = os.waitpid(pid, 0)
        finally:
            os.close(terminal)
        return os.waitstatus_to_exitcode(status), captured.decode(errors="replace")

    @unittest.skipIf(WINDOWS, "the visible question is answered through a Unix PTY")
    def test_the_answer_at_a_terminal_decides(self):
        machine = self.machine()
        code, output = self.answer_at_a_terminal(machine, ["install", "--version", "1.0.0"], b"n\n")
        self.assertEqual(code, 2, output)
        self.assertIn("Install 1.0.0 on this machine? [y/N]", output)
        self.assertIn("Installation declined.", output)
        self.assertFalse(machine.binary.exists())
        code, output = self.answer_at_a_terminal(machine, ["install", "--version", "1.0.0"], b"y\n")
        self.assertEqual(code, 0, output)
        self.assertEqual(machine.self_version(), "1.0.0")

    @unittest.skipIf(WINDOWS, "the visible question is answered through a Unix PTY")
    def test_a_declined_question_is_not_asked_again(self):
        # An earlier installation is unresolved and this request has already
        # tried to recover it. Other refusals then go on to the next worker
        # (exit 3), but that one could only repeat the question.
        machine = self.machine()
        machine.json(["install", "--version", "1.1.0"])
        (machine.k / "operation.json").write_text("broken")
        ident = "declined-retry"
        operation = machine.state / "operations" / hashlib.sha256(ident.encode()).hexdigest()
        operation.mkdir(parents=True)
        (operation / "settlement-failed.json").write_text(json.dumps({
            "protocolVersion": 1, "id": ident, "command": "upgrade", "version": "1.1.0",
            "channel": None, "yes": False, "allowDowngrade": False, "presence": "attended",
            "approvedBy": "terminal operator", "recoveryOnly": False,
        }))
        code, output = self.answer_at_a_terminal(machine, ["upgrade", "--version", "1.1.0"], b"n\n",
            extra={"RAFT_COMPUTER_OPERATION_ID": ident})
        self.assertEqual(output.count("[y/N]"), 1, output)
        self.assertEqual(code, 1, output)
        self.assertIn("Installation declined.", output)
        receipt = machine.receipt(ident)
        self.assertEqual(receipt["code"], "earlier_recovery_pending")
        self.assertEqual(receipt["detail"]["requestCode"], "installation_declined")
        self.assertIn("The installation was declined.", receipt["reason"])
        self.assertNotIn("nothing was changed", receipt["reason"])

    @unittest.skipIf(WINDOWS, "the visible question is answered through a Unix PTY")
    def test_a_declined_question_says_that_the_recovery_left_the_computer_down(self):
        # This run's own recovery stops the Computer and cannot start it again;
        # then the user declines. "Nothing was changed" would be wrong.
        machine, gate = self.upgrade_waiting_in_stop()
        worker = json.loads((machine.state / "gate/upgrade.lock").read_text())["pid"]
        supervisor = int(subprocess.check_output(["ps", "-o", "ppid=", "-p", str(worker)]))
        self.assertNotIn(supervisor, (os.getpid(), 0, 1))
        os.kill(supervisor, signal.SIGKILL)
        os.kill(worker, signal.SIGKILL)
        self.assertIsNotNone(machine.live())
        self.lose_stop_helper(machine, gate)
        ident = "declined-down"
        def answered():
            code, output = self.answer_at_a_terminal(machine, ["upgrade", "--version", "1.1.0"], b"n\n",
                extra={"RAFT_COMPUTER_OPERATION_ID": ident})
            return (code, output) if "Another" not in output else None
        code, output = wait_for(answered, timeout=90)
        self.assertEqual(code, 1, output)
        self.assertEqual(output.count("[y/N]"), 1, output)
        self.assertIn("Installation declined. Raft Computer was not running when this finished. Run `raft-computer start`.", output)
        receipt = machine.receipt(ident)
        self.assertEqual(receipt["code"], "earlier_recovery_pending")
        self.assertIn("The installation was declined. Raft Computer was not running when this finished.", receipt["reason"])
        self.assertNotIn("nothing was changed", receipt["reason"])
        self.assertIsNone(machine.live())

    @unittest.skipUnless(WINDOWS, "only Windows gives a program a console nobody can see")
    def test_a_hidden_console_is_not_asked_for_consent(self):
        # PowerShell ISE and tools that capture output: the console opens, the
        # messages go to a pipe. A question there is seen by nobody.
        machine = self.machine()
        environment = machine.env({"CI": "", "RAFT_COMPUTER_NON_INTERACTIVE": "0"})
        child = subprocess.run(machine.command(["install", "--version", "1.0.0"]), env=environment,
            creationflags=subprocess.CREATE_NEW_CONSOLE, capture_output=True, text=True, timeout=120)
        self.assertEqual(child.returncode, 0, child.stdout + child.stderr)
        self.assertEqual(machine.self_version(), "1.0.0")

    def test_default_path_update_is_idempotent(self):
        machine = self.machine()
        machine.install_dir = machine.home / ".local/bin"
        machine.install_dir.mkdir(parents=True)
        if WINDOWS:
            # GitHub's Windows job is a disposable account. Local verification
            # leaves the real user's registry untouched and reports this scope.
            if os.environ.get("GITHUB_ACTIONS") != "true":
                self.skipTest("Windows user PATH mutation is exercised only in the disposable CI account")
            shell = str(Path(os.environ["SystemRoot"]) / "System32/WindowsPowerShell/v1.0/powershell.exe")
            old = subprocess.check_output([shell, "-NoProfile", "-Command", "[Environment]::GetEnvironmentVariable('Path','User')"], text=True).strip()
            try:
                machine.json(["install", "--version", "1.0.0"], extra={"RAFT_COMPUTER_NO_MODIFY_PATH": "0"})
                machine.json(["upgrade", "--version", "1.1.0"], extra={"RAFT_COMPUTER_NO_MODIFY_PATH": "0"})
                new = subprocess.check_output([shell, "-NoProfile", "-Command", "[Environment]::GetEnvironmentVariable('Path','User')"], text=True).strip()
                self.assertEqual(new.lower().split(";").count(str(machine.install_dir).lower()), 1)
                # The default directory (no RAFT_COMPUTER_INSTALL_DIR) is
                # persisted with Windows separators, and an entry an older
                # installer wrote as `.local/bin` is recognized, not duplicated.
                default = {"RAFT_COMPUTER_NO_MODIFY_PATH": "0", "RAFT_COMPUTER_INSTALL_DIR": None}
                for legacy in (False, True):
                    fresh = self.machine()
                    fresh.install_dir = fresh.home / ".local/bin"
                    seeded = old + ";" + str(fresh.home) + "\\.local/bin" if legacy else old
                    subprocess.run([shell, "-NoProfile", "-Command", "[Environment]::SetEnvironmentVariable('Path',$env:RCI_RESTORE_PATH,'User')"],
                        env={**os.environ, "RCI_RESTORE_PATH": seeded}, check=True)
                    fresh.json(["install", "--version", "1.0.0"], extra=default)
                    new = subprocess.check_output([shell, "-NoProfile", "-Command", "[Environment]::GetEnvironmentVariable('Path','User')"], text=True).strip()
                    normalized = [entry.replace("/", "\\").rstrip("\\").lower() for entry in new.split(";")]
                    self.assertEqual(normalized.count(str(fresh.install_dir).lower()), 1, new)
                    if not legacy:
                        self.assertIn(str(fresh.install_dir), new.split(";"))
            finally:
                subprocess.run([shell, "-NoProfile", "-Command", "[Environment]::SetEnvironmentVariable('Path',$env:RCI_RESTORE_PATH,'User')"],
                    env={**os.environ, "RCI_RESTORE_PATH": old}, check=True)
        else:
            machine.json(["install", "--version", "1.0.0"])
            machine.json(["upgrade", "--version", "1.1.0"])
            profile = (machine.home / ".zshrc").read_text()
            self.assertEqual(profile.count('export PATH="$HOME/.local/bin:$PATH"'), 1)
            # The hint gives the line that works in the current terminal.
            fresh = self.machine()
            fresh.install_dir = fresh.home / ".local/bin"
            fresh.install_dir.mkdir(parents=True)
            result = fresh.run(["install", "--version", "1.0.0"])
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            output = result.stdout + result.stderr
            # Codex wording and order: current terminal, future terminals,
            # where PATH went, then the success line.
            expected_lines = [
                f'==> Current terminal: export PATH="{fresh.install_dir}:$PATH" && raft-computer',
                "==> Future terminals: open a new terminal and run: raft-computer",
                "==> PATH was added to ~/.zshrc",
                "Raft Computer 1.0.0 installed successfully.",
            ]
            positions = [output.find(line) for line in expected_lines]
            self.assertTrue(all(p >= 0 for p in positions), output)
            self.assertEqual(positions, sorted(positions), output)
            # A profile that already carries the line is named, not rewritten.
            configured = self.machine()
            configured.install_dir = configured.home / ".local/bin"
            configured.install_dir.mkdir(parents=True)
            (configured.home / ".zshrc").write_text('export PATH="$HOME/.local/bin:$PATH"\n')
            again = configured.run(["install", "--version", "1.0.0"])
            self.assertEqual(again.returncode, 0, again.stdout + again.stderr)
            self.assertIn("==> PATH is already configured in ~/.zshrc", again.stdout + again.stderr)
            self.assertEqual((configured.home / ".zshrc").read_text().count(".local/bin"), 1)
            # bash: macOS terminals start login shells (.bash_profile), Linux
            # terminals interactive ones (.bashrc).
            bash = self.machine()
            bash.install_dir = bash.home / ".local/bin"
            bash.install_dir.mkdir(parents=True)
            result = bash.run(["install", "--version", "1.0.0"], extra={"SHELL": "/bin/bash"})
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            expected = ".bash_profile" if sys.platform == "darwin" else ".bashrc"
            self.assertIn(f"==> PATH was added to ~/{expected}", result.stdout + result.stderr)
            self.assertIn('export PATH="$HOME/.local/bin:$PATH"', (bash.home / expected).read_text())


if __name__ == "__main__":
    unittest.main()
