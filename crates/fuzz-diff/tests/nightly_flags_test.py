"""Check that nightly rotations combine signed ISMs with gas sweeps."""

from pathlib import Path
import re
import os
import shlex
import tempfile
import subprocess
import unittest


class NightlyFlagsTest(unittest.TestCase):
    ICA_HOST_PARAMS = "/ibc.applications.interchain_accounts.host.v1.MsgUpdateParams"
    @staticmethod
    def scenario(flags, command):
        """The nightly scenario: `v11-upgrade` drives the `upgrade` recording
        through the v10.6.0 -> v11.0.0 binary switch (GO_APPD_NEXT)."""
        if command[-4] == "upgrade" and "GO_APPD_NEXT" in flags:
            return "v11-upgrade"
        return command[-4]

    def test_json_rotation_compares_pfm_acknowledgement_bytes_at_every_version(self):
        runs = self.dry_runs("json", 7)
        self.assertEqual(len(runs), 3)
        for _, command in runs:
            self.assertIn("json_pfm_ack", command[command.index("--ops") + 1].split(","))
        self.assertEqual({command[command.index("--app-version") + 1] for _, command in runs},
                         {"9", "10", "11"})

    def test_v11_upgrade_crosses_from_v10_to_v11_without_a_signal_stop(self):
        runs = [(flags, command) for flags, command in self.dry_runs("deliver-0of1", 7)
                if self.scenario(flags, command) == "v11-upgrade"]
        self.assertTrue(runs)
        for flags, _ in runs:
            self.assertTrue(flags["GO_APPD"].endswith("/celestia-appd"))
            self.assertNotIn("/v11/", flags["GO_APPD"])
            self.assertTrue(flags["GO_APPD_NEXT"].endswith("/v11/celestia-appd"))
            self.assertNotIn("DELIVER_REPLAY_STOP", flags)

    def test_each_ism_mode_runs_with_and_without_gas_sweeps(self):
        source = (Path(__file__).resolve().parents[1] / "nightly.sh").read_text()
        functions = []
        for name in ("pick", "deliver_flags"):
            match = re.search(rf"^{name}\(\) \{{\n.*?^\}}", source, re.M | re.S)
            self.assertIsNotNone(match, f"missing {name} function")
            functions.append(match.group())
        result = subprocess.run(
            ["bash", "-c", "\n".join(functions) +
             '\nfor seed in {0..8}; do deliver_flags hyperlane "$seed"; done'],
            check=True, capture_output=True, text=True,
        )
        combinations = set()
        for line in result.stdout.splitlines():
            flags = dict(word.split("=", 1) for word in line.split())
            self.assertEqual(flags["DELIVER_HL"], "1")
            self.assertEqual("DELIVER_HL_REJECT" in flags, flags["DELIVER_HL_ISM"] != "noop")
            self.assertEqual("DELIVER_HL_REGISTRY_REQUIRE" in flags,
                             flags["DELIVER_HL_ISM"] == "merkle-root")
            if ("DELIVER_GOVPASS" in flags and
                    "DELIVER_GOV_ABSTAIN_REQUIRE" not in flags):
                self.assertEqual(flags["DELIVER_GOV_REQUIRE"], self.ICA_HOST_PARAMS)
            else:
                self.assertNotIn("DELIVER_GOV_REQUIRE", flags)
            combinations.add((flags["DELIVER_HL_ISM"], "DELIVER_SWEEP" in flags))
        self.assertEqual(combinations, {
            (mode, sweep)
            for mode in ("noop", "message-id", "merkle-root")
            for sweep in (False, True)
        })


    def late_phase_gate(self, blocks_per_run, blocks="300"):
        """The gate's exit code for runs whose late phase held the pending
        upgrade for these numbers of blocks (None: the run printed none)."""
        source = (Path(__file__).resolve().parents[1] / "nightly.sh").read_text()
        match = re.search(r"^late_phase_gate\(\) \{\n.*?^\}", source, re.M | re.S)
        self.assertIsNotNone(match, "missing late_phase_gate function")
        with tempfile.TemporaryDirectory() as folder:
            for i, n in enumerate(blocks_per_run):
                line = "" if n is None else (
                    "UPGRADE late phase: non-raising upgrade pending for "
                    f"{n} blocks after its height\n")
                (Path(folder) / f"upgrade-s{i}-IBC.out").write_text("PHASE x\n" + line)
            return subprocess.run(
                ["bash", "-uo", "pipefail", "-c",
                 match.group() + "\nlate_phase_gate"],
                env={**os.environ, "FINDINGS": folder, "BLOCKS": blocks},
                capture_output=True, text=True,
            ).returncode

    def test_upgrade_shard_fails_when_most_runs_miss_the_late_phase(self):
        self.assertEqual(self.late_phase_gate([200, 180, 0]), 0)
        self.assertEqual(self.late_phase_gate([200, None]), 0)
        self.assertEqual(self.late_phase_gate([200, 0, None]), 1)
        self.assertEqual(self.late_phase_gate([0]), 1)
        # No run, or runs too short to get there: nothing to check.
        self.assertEqual(self.late_phase_gate([]), 0)
        self.assertEqual(self.late_phase_gate([0], blocks="100"), 0)

    def dry_runs(self, job, seed):
        script = Path(__file__).resolve().parents[1] / "nightly.sh"
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            # No oracle invocation or network access in a selection test.
            (root / "go").write_text("#!/bin/sh\nexit 0\n")
            (root / "go").chmod(0o755)
            result = subprocess.run(
                ["bash", str(script), job, str(seed), str(root / "findings")],
                env={**os.environ, "DEVNET_BIN": folder, "DRY_RUN": "1",
                     "BUDGET_SECS": "5400", "BLOCKS": "300",
                     "PATH": folder + os.pathsep + os.environ["PATH"]},
                check=True, capture_output=True, text=True,
            )
        runs = []
        for line in result.stdout.splitlines():
            if not line.startswith("RUN "):
                continue
            words = shlex.split(line.partition(": ")[2])
            flags = {}
            while "=" in words[0]:
                key, value = words.pop(0).split("=", 1)
                self.assertNotIn(key, flags)
                flags[key] = value
            runs.append((flags, words))
        return runs

    def test_mainnet_job_runs_every_harness_from_mainnet_shaped_state(self):
        runs = self.dry_runs("mainnet-0of1", 7)
        kinds = set()
        seeds = []
        for flags, command in runs:
            self.assertEqual(flags["FUZZ_MAINNET"], "0.05")
            seeds.append(command[-1])
            script = Path(command[0]).name
            if script == "pp-diff.sh":
                kinds.add(("pp", command[-3]))
            elif command[-4] == "v9-upgrade":
                kinds.add(("upgrade", "v9-upgrade"))
                self.assertTrue(flags["GO_APPD"].endswith("/v9/celestia-appd"))
                self.assertIn("GO_APPD_NEXT", flags)
                self.assertIn("DELIVER_UPGRADE", flags)
                # A run where the upgrade never happens must fail.
                self.assertEqual(flags["DELIVER_UPGRADE_SWITCH_REQUIRE"], "1")
            else:
                kinds.add(("deliver", command[-4]))
        self.assertEqual(kinds, {("deliver", "empty"), ("deliver", "v9-empty"),
                                 ("pp", "empty"), ("pp", "v9-empty"),
                                 ("upgrade", "v9-upgrade")})
        # Every run generates its own state: no seed repeats.
        self.assertEqual(len(seeds), len(set(seeds)))

    def test_upgrade_rotation_covers_signed_modes_and_flag_combinations(self):
        observed = set()
        for seed in range(18):
            runs = self.dry_runs("upgrade-0of1", seed)
            self.assertEqual(len(runs), 3)
            for flags, command in runs:
                self.assertEqual(command[-4], "v9-upgrade")
                self.assertEqual(flags["DELIVER_HL"], "1")
                self.assertIn("GO_APPD_NEXT", flags)
                self.assertIn("DELIVER_UPGRADE", flags)
                self.assertNotIn("DELIVER_HL_REJECT", flags)
                observed.add((flags["DELIVER_HL_ISM"],
                              "DELIVER_WIRE" in flags,
                              "DELIVER_SWEEP" in flags,
                              "DELIVER_RECHECK" in flags))
        # Existing WIRE and RECHECK alternate in opposite settings.
        self.assertEqual(observed, {
            (mode, wire, sweep, not wire)
            for mode in ("noop", "message-id", "merkle-root")
            for wire in (False, True) for sweep in (False, True)
        })

    def test_signal_stop_upgrade_omits_only_the_impossible_governance_gate(self):
        runs = self.dry_runs("deliver-0of1", 7)
        governance = [
            (flags, self.scenario(flags, command))
            for flags, command in runs
            if "DELIVER_GOVPASS" in flags
        ]
        upgrades = [flags for flags, scenario in governance if scenario == "upgrade"]
        self.assertTrue(upgrades)
        for flags in upgrades:
            self.assertEqual(flags["DELIVER_REPLAY_STOP"], "signal")
            self.assertNotIn("DELIVER_GOV_REQUIRE", flags)
        for flags, scenario in governance:
            if scenario != "upgrade":
                self.assertEqual(flags["DELIVER_GOV_REQUIRE"], self.ICA_HOST_PARAMS)

    def test_message_type_url_does_not_create_artifact_subdirectories(self):
        script = Path(__file__).resolve().parents[1] / "nightly.sh"
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            (root / "go").write_text("#!/bin/sh\nexit 0\n")
            (root / "go").chmod(0o755)
            result = subprocess.run(
                ["bash", str(script), "deliver-0of1", "7", str(root / "findings")],
                env={**os.environ, "DEVNET_BIN": folder, "DRY_RUN": "1",
                     "BUDGET_SECS": "5400", "BLOCKS": "300",
                     "PATH": folder + os.pathsep + os.environ["PATH"]},
                check=True, capture_output=True, text=True,
            )
        required = [line for line in result.stdout.splitlines()
                    if line.startswith("RUN ") and "GOV_REQUIRE=" in line]
        self.assertTrue(required)
        for line in required:
            name, command = line.removeprefix("RUN ").split(": ", 1)
            self.assertNotIn("/", name)
            self.assertIn("GOV_REQUIRE=%2Fibc.applications", name)
            self.assertIn(f"DELIVER_GOV_REQUIRE={self.ICA_HOST_PARAMS}", command)

    def test_full_campaign_includes_each_mode_and_preserves_upgrade_seeds(self):
        runs = self.dry_runs("campaign-0of1", 7)
        scenarios = {"hyperlane", "zkism-forwarding", "v9-hyperlane",
                     "v9-zkism-forwarding"}
        coverage = set()
        upgrades = []
        abstain = set()
        for flags, command in runs:
            scenario = self.scenario(flags, command)
            if ("DELIVER_GOVPASS" in flags and
                    "DELIVER_GOV_ABSTAIN_REQUIRE" not in flags and
                    scenario != "upgrade"):
                self.assertEqual(flags["DELIVER_GOV_REQUIRE"], self.ICA_HOST_PARAMS)
            else:
                self.assertNotIn("DELIVER_GOV_REQUIRE", flags)
            if scenario == "upgrade":
                self.assertEqual(flags.get("DELIVER_REPLAY_STOP"), "signal")
            if "DELIVER_GOV_ABSTAIN_REQUIRE" in flags:
                self.assertEqual(flags["DELIVER_GOV_ABSTAIN_REQUIRE"], "1")
                self.assertEqual(flags["DELIVER_GOVPASS"], "1")
                self.assertNotIn("DELIVER_GOV_REQUIRE", flags)
                abstain.add((scenario, int(command[-1])))
            if scenario == "v9-upgrade":
                upgrades.append((int(command[-1]), flags["DELIVER_HL_ISM"]))
                self.assertNotIn("DELIVER_HL_REJECT", flags)
                self.assertTrue(all(flags[key] == "1" for key in
                                    ("DELIVER_IBC", "DELIVER_HL", "DELIVER_WIRE",
                                     "DELIVER_SWEEP", "DELIVER_RECHECK")))
            elif scenario in scenarios:
                mode = flags["DELIVER_HL_ISM"]
                self.assertEqual(flags["DELIVER_HL"], "1")
                self.assertEqual("DELIVER_HL_REJECT" in flags, mode != "noop")
                self.assertEqual("DELIVER_HL_REGISTRY_REQUIRE" in flags,
                                 mode == "merkle-root")
                coverage.add((scenario, mode, "DELIVER_GOVPASS" in flags))
            else:
                self.assertNotIn("DELIVER_HL_ISM", flags)
        self.assertEqual(coverage, {
            (scenario, mode, gov)
            for scenario in scenarios
            for mode in ("noop", "message-id", "merkle-root")
            for gov in (False, True)
        })
        self.assertEqual({seed for seed, _ in upgrades}, set(range(701, 713)))
        self.assertEqual(len(upgrades), 12)
        self.assertEqual([mode for _, mode in upgrades],
                         ["noop", "message-id", "merkle-root"] * 4)
        self.assertEqual(abstain, {("gov", 9), ("v9-gov", 9)})

    def test_campaign_shards_partition_required_signed_runs(self):
        full = self.dry_runs("campaign-0of1", 7)
        shards = [run for shard in range(8)
                  for run in self.dry_runs(f"campaign-{shard}of8", 7)]
        def identity(run):
            flags, command = run
            return (tuple(sorted((k, v) for k, v in flags.items()
                                 if k not in ("GO_APPD", "GO_APPD_NEXT"))),
                    tuple(command))
        self.assertCountEqual(list(map(identity, shards)), list(map(identity, full)))


if __name__ == "__main__":
    unittest.main()
