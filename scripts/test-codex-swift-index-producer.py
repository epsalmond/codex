#!/usr/bin/env python3
"""Focused checks, including a real Swift Index Store when run under Xcode."""

import importlib.machinery
import importlib.util
import json
import os
from pathlib import Path
import shutil
import sqlite3
import stat
import subprocess
import sys
import tempfile
import unittest


PRODUCER = Path(__file__).with_name("codex-swift-index-producer").resolve()
LOADER = importlib.machinery.SourceFileLoader("swift_producer", str(PRODUCER))
PRODUCER_MODULE = importlib.util.module_from_spec(
    importlib.util.spec_from_loader(LOADER.name, LOADER)
)
LOADER.exec_module(PRODUCER_MODULE)


class CoordinatesTest(unittest.TestCase):
    def test_verified_unicode_and_escaped_tokens(self):
        self.assertEqual(
            PRODUCER_MODULE.token_range([b"func idleGate() {}"], 1, 6, "idleGate(_:)"),
            (6, 14),
        )
        line = 'let 👩‍🚀 = "é"; idleGate()'.encode("utf-8")
        self.assertEqual(
            PRODUCER_MODULE.token_range(
                [line], 1, line.index(b"idleGate") + 1, "idleGate()"
            ),
            (16, 24),
        )
        for column in (5, 6):
            self.assertEqual(
                PRODUCER_MODULE.token_range([b"var `class` = 1"], 1, column, "class"),
                (5, 12),
            )

    def test_rejects_mismatched_tokens_and_invalid_byte_columns(self):
        for line, column, name in (
            (b"func idleGateLater() {}", 6, "idleGate"),
            (b"func otheridleGate() {}", 11, "idleGate"),
            (b"#expand()", 2, "expand"),
            ("é".encode("utf-8"), 2, "é"),
            (b"a <<= 2", 3, "<<"),
        ):
            self.assertIsNone(PRODUCER_MODULE.token_range([line], 1, column, name))


@unittest.skipUnless(
    sys.platform == "darwin" and shutil.which("xcrun"), "requires Xcode"
)
class NativeIndexStoreTest(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="codex-swift-producer-test-")
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        self.checkout = self.root / "checkout"
        self.checkout.mkdir()
        (self.checkout / "Definition.swift").write_text(
            "/* résumé 😀 */ public func idleGate() -> Bool { true }\n",
            encoding="utf-8",
        )
        (self.checkout / "Reference.swift").write_text(
            "/* naïve 😀 */ public func isIdle() -> Bool { idleGate() }\n",
            encoding="utf-8",
        )
        (self.checkout / "Unbuilt.swift").write_text(
            "func unbuilt() {}\n", encoding="utf-8"
        )
        (self.checkout / "Unregistered.swift").write_text(
            "func unregistered() {}\n", encoding="utf-8"
        )
        self.build = self.root / "build"
        self.build.mkdir(mode=0o700)
        self.config = self.root / "registry"
        self.config.write_text(str(self.checkout), encoding="utf-8")
        # Stub the Rust CLI boundary only. The native Swift compiler and Index Store are real.
        self.broker = self.root / "manifest-tool"
        self.broker.write_text(
            """#!/usr/bin/env python3
import hashlib
import json
from pathlib import Path
import sys

assert sys.argv[1::2] == ['--config', '--manifest']
assert sys.argv[-1] == 'test-swift'
root = Path(Path(sys.argv[2]).read_text())
fingerprint = hashlib.sha256(b'codex-managed-index-v1\\0')
files = {}
for source in sorted(root.glob('*.swift')):
    if source.name == 'Unregistered.swift':
        continue
    digest = hashlib.sha256(source.read_bytes()).hexdigest()
    files[source.name] = digest
    name = source.name.encode()
    fingerprint.update(len(name).to_bytes(8, 'little'))
    fingerprint.update(name)
    fingerprint.update(digest.encode())
print(json.dumps({'fingerprint': fingerprint.hexdigest(), 'files': files}))
""",
            encoding="utf-8",
        )
        self.broker.chmod(0o700)
        self.store = self.build / "index"
        self.output = self.root / "index.sqlite3"
        self.sdk = subprocess.check_output(
            ["xcrun", "--sdk", "macosx", "--show-sdk-path"], text=True
        ).strip()
        self.capture = self.run_producer("capture")
        self.assertEqual(self.capture.returncode, 0, self.capture.stderr)

    def run_producer(self, command):
        extra = (
            ["--store", self.store, "--output", self.output]
            if command == "index"
            else []
        )
        return subprocess.run(
            [
                sys.executable,
                PRODUCER,
                command,
                "--checkout",
                self.checkout,
                "--workspace",
                "test-swift",
                "--config",
                self.config,
                "--broker",
                self.broker,
                "--build-dir",
                self.build,
                *extra,
            ],
            capture_output=True,
            text=True,
            check=False,
        )

    def compile_primary(
        self, primary, *others, module="NavigationFixture", virtual_output=None
    ):
        output = self.build / f"{module}-{primary.stem}.o"
        if virtual_output:
            output = (
                self.build
                / "DerivedData/Build/Intermediates.noindex"
                / virtual_output.relative_to("/")
            )
            output.parent.mkdir(parents=True, exist_ok=True)
        subprocess.run(
            [
                "xcrun",
                "swiftc",
                "-frontend",
                "-emit-object" if virtual_output else "-typecheck",
                "-sdk",
                self.sdk,
                "-module-name",
                module,
                "-primary-file",
                primary,
                *others,
                "-index-store-path",
                self.store,
                "-index-unit-output-path",
                virtual_output or output,
                *(["-o", output] if virtual_output else []),
            ],
            check=True,
        )
        return output

    def compile(self, root):
        definition = root / "Definition.swift"
        reference = root / "Reference.swift"
        self.compile_primary(definition, reference)
        self.compile_primary(reference, definition)

    def test_real_store_exports_matching_usr_and_exact_unicode_ranges(self):
        self.compile(self.checkout)
        result = self.run_producer("index")
        self.assertEqual(result.returncode, 0, result.stderr)
        receipt = json.loads(result.stdout)
        self.assertEqual(receipt["documents"], 2)
        self.assertEqual(receipt["coverage"], "partial")
        self.assertEqual(stat.S_IMODE(self.output.stat().st_mode), 0o400)
        database = sqlite3.connect(
            f"{self.output.as_uri()}?mode=ro&immutable=1", uri=True
        )
        self.addCleanup(database.close)
        self.assertEqual(database.execute("PRAGMA user_version").fetchone(), (1,))
        self.assertEqual(
            database.execute("SELECT * FROM generation").fetchall(),
            [("test-swift", str(self.checkout), receipt["fingerprint"])],
        )
        self.assertEqual(
            database.execute("SELECT path FROM documents ORDER BY path").fetchall(),
            [("Definition.swift",), ("Reference.swift",)],
        )
        rows = database.execute("""SELECT path, start_line, start_column, end_line, end_column,
                                          symbol, definition FROM occurrences
                                   WHERE instr(symbol, 'idleGate') ORDER BY path""").fetchall()
        self.assertEqual(len(rows), 2)
        self.assertEqual(rows[0][:5], ("Definition.swift", 1, 28, 1, 36))
        self.assertEqual(rows[1][:5], ("Reference.swift", 1, 46, 1, 54))
        self.assertEqual(rows[0][5], rows[1][5])
        self.assertEqual((rows[0][6], rows[1][6]), (1, 0))

    def test_virtual_xcode_outputs_require_fresh_captured_objects(self):
        self.store = self.build / "DerivedData/Index.noindex/DataStore"
        definition = self.checkout / "Definition.swift"
        reference = self.checkout / "Reference.swift"
        virtual = Path("/Fixture.build/Debug/Fixture.build/Objects-normal/arm64")
        outputs = [
            self.compile_primary(
                primary, other, virtual_output=virtual / (primary.stem + ".o")
            )
            for primary, other in ((definition, reference), (reference, definition))
        ]
        accepted = self.run_producer("index")
        self.assertEqual(accepted.returncode, 0, accepted.stderr)
        self.assertEqual(json.loads(accepted.stdout)["documents"], 2)
        self.output = self.root / "rejected.sqlite3"
        for output in outputs:
            os.utime(output, (1, 1))
        rejected = self.run_producer("index")
        self.assertIn("no Swift record dependencies", rejected.stderr)
        self.assertFalse(self.output.exists())

    def test_other_checkout_is_rejected_with_no_database(self):
        unrelated = self.root / "other-checkout"
        shutil.copytree(self.checkout, unrelated)
        self.compile(unrelated)
        result = self.run_producer("index")
        self.assertIn("no Swift record dependencies", result.stderr)
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(self.output.exists())

    def test_changed_input_is_rejected_with_no_database(self):
        self.compile(self.checkout)
        (self.checkout / "Definition.swift").write_text(
            "// changed\n", encoding="utf-8"
        )
        result = self.run_producer("index")
        self.assertIn("saved inputs changed during the Swift build", result.stderr)
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(self.output.exists())

    def test_compiled_unregistered_source_is_rejected_with_no_database(self):
        self.compile(self.checkout)
        self.compile_primary(self.checkout / "Unregistered.swift")
        result = self.run_producer("index")
        self.assertIn(
            "compiled Swift source is outside the saved manifest", result.stderr
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(self.output.exists())

    def test_store_file_predating_capture_is_rejected_with_no_database(self):
        self.compile(self.checkout)
        unit = next(self.store.glob("*/units/*"))
        os.utime(unit, (1, 1))
        result = self.run_producer("index")
        self.assertIn("Index Store file predates the capture", result.stderr)
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(self.output.exists())

    def test_distinct_usrs_at_one_position_are_omitted(self):
        self.compile(self.checkout)
        self.compile_primary(self.checkout / "Definition.swift", module="OtherModule")
        result = self.run_producer("index")
        self.assertEqual(result.returncode, 0, result.stderr)
        database = sqlite3.connect(
            f"{self.output.as_uri()}?mode=ro&immutable=1", uri=True
        )
        self.addCleanup(database.close)
        self.assertEqual(
            database.execute("""SELECT path, definition FROM occurrences
                                             WHERE instr(symbol, 'idleGate')""").fetchall(),
            [("Reference.swift", 0)],
        )

    def test_reverted_input_is_rejected_with_no_database(self):
        self.compile(self.checkout)
        definition = self.checkout / "Definition.swift"
        contents = definition.read_bytes()
        definition.write_bytes(b"// changed\n")
        definition.write_bytes(contents)
        result = self.run_producer("index")
        self.assertIn("input changed during the build", result.stderr)
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(self.output.exists())


if __name__ == "__main__":
    unittest.main()
