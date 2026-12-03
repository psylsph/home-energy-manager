#!/usr/bin/env python3
"""Tests for scripts/check-givtcp-contract.py, offline.

GivTCP's files are stood in for by small sources with the same shape, so
these never touch the network. Also checks that the simulator's copy of the
contract is HEM's, when the simulator is checked out next to HEM.
"""

import copy
import importlib.util
import json
import os
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts" / "check-givtcp-contract.py"
CONTRACT = ROOT / "tests" / "fixtures" / "givtcp-model-contract.json"
SIMULATOR_COPY = (
    Path(os.environ.get("GIVENERGY_SIMULATOR_DIR", Path.home() / "repos" / "givenergy-simulator"))
    / "crates" / "sim-registers" / "tests" / "fixtures" / "givtcp-model-contract.json"
)

spec = importlib.util.spec_from_file_location("check_givtcp_contract", SCRIPT)
assert spec and spec.loader
checker = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = checker
spec.loader.exec_module(checker)

PAUSE_REGISTERS = '''
def pause_registers(model, arm_fw):
    """The pause registers this model can write"""
    if model == Model.AC:
        if arm_fw is not None and int(arm_fw) >= AC_PAUSE_MIN_ARM_FW:
            return frozenset({PAUSE_MODE_REGISTER})
        return frozenset()
    if model in PAUSE_MODELS:
        return PAUSE_REGISTERS
    if model == Model.HYBRID_GEN1 and arm_fw is not None and int(arm_fw) >= GEN1_PAUSE_MIN_ARM_FW:
        return frozenset({PAUSE_MODE_REGISTER})
    return frozenset()
'''

PATCHES = '''
GEN1_PAUSE_MIN_ARM_FW = 187
AC_PAUSE_MIN_ARM_FW = 200
PAUSE_MODELS = frozenset({Model.ALL_IN_ONE, Model.GATEWAY, Model.HYBRID_GEN2, Model.HYBRID_GEN3,
                          Model.HYBRID_HV_GEN3, Model.ALL_IN_ONE_HYBRID})
''' + PAUSE_REGISTERS + '''
manifest.CAPABILITIES["is_three_phase"] = manifest.CAPABILITIES["is_three_phase"] - {Model.ALL_IN_ONE_HYBRID}
'''

MANIFEST = '''
CAPABILITIES = {
    "is_three_phase": frozenset(
        {
            Model.HYBRID_3PH,
            Model.AC_3PH,
            Model.AIO_COMMERCIAL,
            Model.ALL_IN_ONE_HYBRID,
        }
    ),
    "is_ac_coupled": frozenset({Model.AC, Model.AC_3PH}),
}
'''

def _slot_lines(kind, numbers, indent):
    return "".join(f"{indent}timeslots['{kind}_start_time_slot_{n}'] = slot\n" for n in numbers)


# GivTCP/read.py's shape: charge 1 and discharge 1-2 on every model, the rest
# under the 10-slot condition, and the Gateway calling it only in parallel.
READ = (
    "def getTimeslots(plant, multi_output_old=None):\n"
    "    timeslots = {}\n"
    + _slot_lines("Discharge", [1, 2], "    ")
    + _slot_lines("Charge", [1], "    ")
    + "    try:\n"
    "        model = resolvedModel(plant, GEInv)\n"
    "        if model in [Model.ALL_IN_ONE, Model.ALL_IN_ONE_HYBRID, Model.AC_3PH, Model.HYBRID_3PH, "
    "Model.GATEWAY, Model.HYBRID_GEN4, Model.HYBRID_HV_GEN3] or "
    "(model == Model.HYBRID_GEN3 and int(GEInv.arm_firmware_version)>302):\n"
    + _slot_lines("Charge", range(2, 11), "            ")
    + _slot_lines("Discharge", range(3, 11), "            ")
    + "    except:\n"
    "        pass\n"
    "    return timeslots, {}\n"
    "\n"
    "def processGateway(plant):\n"
    "    timeslots = {}\n"
    "    if GEInv.parallel_aio_online_num>1:\n"
    "        res = getTimeslots(plant, multi_output_old)\n"
)

# The stand-in requirements.txt pins whatever fork commit the contract records, so
# moving the contract to a new GivTCP pin doesn't mean editing this test too.
FORK = json.loads(CONTRACT.read_text())["modbus_fork"]["commit"]
REQUIREMENTS = (
    "givenergy-modbus @ https://github.com/britkat1980/givenergy-modbus/archive/"
    f"{FORK}.zip \\\n    --hash=sha256:abc\n"
)


def contract_for(patches_text):
    """The real contract, with the fingerprint of the stand-in source."""
    contract = json.loads(CONTRACT.read_text())
    contract["givtcp"]["pause_registers_fingerprint"] = checker.parse_patches(patches_text)[
        "pause_registers_fingerprint"
    ]
    return contract


def run(contract, patches=PATCHES, manifest=MANIFEST, requirements=REQUIREMENTS, read=READ):
    return checker.check(
        contract,
        checker.parse_patches(patches),
        checker.parse_manifest(manifest),
        checker.pinned_fork(requirements),
        checker.parse_timeslots(read),
    )


class ContractCheck(unittest.TestCase):
    def test_the_contract_matches_these_givtcp_rules(self):
        self.assertEqual(run(contract_for(PATCHES)), [])

    def test_a_new_ac_firmware_floor_is_caught(self):
        patches = PATCHES.replace("AC_PAUSE_MIN_ARM_FW = 200", "AC_PAUSE_MIN_ARM_FW = 214")
        problems = run(contract_for(patches), patches=patches)
        self.assertTrue(any("AC_PAUSE_MIN_ARM_FW is 214" in p for p in problems), problems)
        self.assertTrue(any("0x3001 ARM 200" in p for p in problems), problems)

    def test_a_model_joining_the_pause_list_is_caught(self):
        patches = PATCHES.replace("Model.HYBRID_GEN2,", "Model.HYBRID_GEN2, Model.HYBRID_GEN4,")
        problems = run(contract_for(patches), patches=patches)
        self.assertTrue(any("PAUSE_MODELS" in p for p in problems), problems)
        self.assertTrue(any("0x8304" in p and "mode_and_window" in p for p in problems), problems)

    def test_a_change_to_pause_registers_logic_is_caught(self):
        changed = PATCHES.replace("int(arm_fw) >= AC_PAUSE_MIN_ARM_FW", "int(arm_fw) > AC_PAUSE_MIN_ARM_FW")
        problems = run(contract_for(PATCHES), patches=changed)
        self.assertTrue(any("pause_registers() has changed" in p for p in problems), problems)

    def test_comments_and_layout_in_pause_registers_dont_count(self):
        reworded = PATCHES.replace(
            '"""The pause registers this model can write"""', '"""Which pause registers."""\n    # a comment'
        )
        self.assertEqual(run(contract_for(PATCHES), patches=reworded), [])

    def test_dropping_the_aio_hybrid_patch_is_caught(self):
        patches = "\n".join(l for l in PATCHES.splitlines() if "is_three_phase" not in l)
        problems = run(contract_for(patches), patches=patches)
        self.assertTrue(any("0x8201" in p and "three-phase is true" in p for p in problems), problems)

    def test_a_new_fork_pin_is_caught(self):
        requirements = REQUIREMENTS.replace(FORK, "b" * 40)
        problems = run(contract_for(PATCHES), requirements=requirements)
        self.assertTrue(any("now pins" in p for p in problems), problems)

    def test_a_contract_row_that_disagrees_is_caught(self):
        contract = contract_for(PATCHES)
        row = next(r for r in contract["rows"] if r["code"] == "8001")
        row["givtcp"]["pause"] = "mode"
        problems = run(contract)
        self.assertTrue(any("0x8001" in p for p in problems), problems)

    # -- schedule slots (issue #519) --

    def test_a_model_joining_the_10_slot_list_is_caught(self):
        read = READ.replace("Model.HYBRID_GEN4,", "Model.HYBRID_GEN4, Model.AC,")
        problems = run(contract_for(PATCHES), read=read)
        self.assertTrue(any("publishes 10 slots on" in p for p in problems), problems)
        self.assertTrue(any("0x3001 ARM 200" in p and "'charge': 10" in p for p in problems), problems)

    def test_a_new_gen3_firmware_gate_is_caught(self):
        read = READ.replace(">302", ">311")
        problems = run(contract_for(PATCHES), read=read)
        self.assertTrue(any("above ARM 311" in p for p in problems), problems)
        self.assertTrue(any("0x2001 ARM 311" in p and "'charge': 1" in p for p in problems), problems)
        self.assertFalse(any("ARM 318" in p for p in problems), problems)

    def test_a_slot_every_model_gains_is_caught(self):
        read = READ.replace(
            "    try:\n", "    timeslots['Charge_start_time_slot_2'] = slot\n    try:\n", 1
        )
        problems = run(contract_for(PATCHES), read=read)
        self.assertTrue(any("0x3001 ARM 200" in p and "'charge': 2" in p for p in problems), problems)

    def test_the_gateway_publishing_with_one_aio_is_caught(self):
        read = READ.replace("    if GEInv.parallel_aio_online_num>1:\n        res", "    if True:\n        res")
        problems = run(contract_for(PATCHES), read=read)
        self.assertTrue(any("0x7001" in p and "'parallel_only': False" in p for p in problems), problems)
        self.assertFalse(any("0x8001" in p for p in problems), problems)

    def test_ems_publishes_no_inverter_slots(self):
        contract = contract_for(PATCHES)
        row = next(r for r in contract["rows"] if r["code"] == "5001")
        row["givtcp_slots"] = {"charge": 1, "discharge": 2, "parallel_only": False}
        problems = run(contract)
        self.assertTrue(any("0x5001" in p for p in problems), problems)

    def test_every_reshape_of_the_10_slot_condition_is_a_read_error(self):
        # A rewritten condition must fail loudly, never be read as some other rule.
        condition = (
            "model in [Model.ALL_IN_ONE, Model.ALL_IN_ONE_HYBRID, Model.AC_3PH, Model.HYBRID_3PH, "
            "Model.GATEWAY, Model.HYBRID_GEN4, Model.HYBRID_HV_GEN3] or "
            "(model == Model.HYBRID_GEN3 and int(GEInv.arm_firmware_version)>302)"
        )
        self.assertIn(condition, READ)
        reshapes = {
            "models from a variable": condition.replace(
                "[Model.ALL_IN_ONE, Model.ALL_IN_ONE_HYBRID, Model.AC_3PH, Model.HYBRID_3PH, "
                "Model.GATEWAY, Model.HYBRID_GEN4, Model.HYBRID_HV_GEN3]",
                "TEN_SLOT_MODELS",
            ),
            "the firmware gate alone": condition.replace(
                "(model == Model.HYBRID_GEN3 and int(GEInv.arm_firmware_version)>302)",
                "(int(GEInv.arm_firmware_version)>302)",
            ),
            "another model gated": condition.replace("Model.HYBRID_GEN3 and", "Model.HYBRID_GEN4 and"),
            "an inclusive gate": condition.replace(">302", ">=303"),
            "the gate in a constant": condition.replace(">302", ">GEN3_GATE"),
        }
        for name, reshaped in reshapes.items():
            with self.subTest(name), self.assertRaises(checker.SourceError):
                checker.parse_timeslots(READ.replace(condition, reshaped))

    def test_a_reshaped_source_is_a_read_error_not_a_pass(self):
        with self.assertRaises(checker.SourceError):
            checker.parse_patches("AC_PAUSE_MIN_ARM_FW = 200\n")
        with self.assertRaises(checker.SourceError):
            checker.parse_manifest("CAPABILITIES = {}\n")
        with self.assertRaises(checker.SourceError):
            checker.pinned_fork("givenergy-modbus==2.13.0\n")
        with self.assertRaises(checker.SourceError):
            checker.parse_timeslots("def getSlots():\n    pass\n")
        with self.assertRaises(checker.SourceError):
            checker.parse_timeslots(READ.replace("or (model == Model.HYBRID_GEN3", "and (model == Model.HYBRID_GEN3"))

    def test_main_reads_a_directory_and_reports(self):
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            (base / "modbus_patches.py").write_text(PATCHES)
            (base / "requirements.txt").write_text(REQUIREMENTS)
            (base / "manifest.py").write_text(MANIFEST)
            (base / "read.py").write_text(READ)
            contract = base / "contract.json"
            contract.write_text(json.dumps(contract_for(PATCHES)))
            self.assertEqual(checker.main(["--dir", tmp, "--contract", str(contract)]), 0)
            broken = contract_for(PATCHES)
            broken["constants"]["GEN1_PAUSE_MIN_ARM_FW"] = 186
            contract.write_text(json.dumps(broken))
            self.assertEqual(checker.main(["--dir", tmp, "--contract", str(contract)]), 1)
            (base / "manifest.py").unlink()
            self.assertEqual(checker.main(["--dir", tmp, "--contract", str(contract)]), 2)
            (base / "manifest.py").write_text(MANIFEST)
            (base / "read.py").unlink()
            self.assertEqual(checker.main(["--dir", tmp, "--contract", str(contract)]), 2)


class SimulatorCopy(unittest.TestCase):
    def test_the_simulator_holds_the_same_contract(self):
        if not SIMULATOR_COPY.exists():
            self.skipTest(f"no simulator checkout at {SIMULATOR_COPY.parents[4]}")
        self.assertEqual(
            json.loads(SIMULATOR_COPY.read_text()),
            json.loads(CONTRACT.read_text()),
            f"copy tests/fixtures/givtcp-model-contract.json to {SIMULATOR_COPY}",
        )


class ContractShape(unittest.TestCase):
    def test_every_deviation_names_an_issue_and_a_reason(self):
        contract = json.loads(CONTRACT.read_text())
        for row in contract["rows"]:
            for side in ("hem_deviations", "sim_deviations"):
                for field, deviation in row.get(side, {}).items():
                    with self.subTest(code=row["code"], arm_fw=row["arm_fw"], side=side, field=field):
                        self.assertGreater(deviation["issue"], 0)
                        self.assertTrue(deviation["why"].strip())
                        self.assertNotEqual(deviation["value"], copy.deepcopy(row["givtcp"]).get(field, object()))


if __name__ == "__main__":
    unittest.main()
