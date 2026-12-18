"""Validate synthetic Runner-owned session fixtures with a non-Rust consumer."""

import copy
import json
from pathlib import Path
import unittest

from jsonschema import Draft202012Validator


class SessionContractTest(unittest.TestCase):
    def setUp(self):
        self.path = Path(__file__).resolve().parents[1] / "contracts" / "v1"
        schema_path = self.path / "session.schema.json"
        self.assertTrue(schema_path.is_file(), "the Runner session schema is not published")
        schema = json.loads(schema_path.read_text())
        Draft202012Validator.check_schema(schema)
        self.validator = Draft202012Validator(schema)
        self.example = json.loads((self.path / "session-example.json").read_text())

    def test_reference_session_is_valid(self):
        self.validator.validate(self.example)

    def test_unsupported_version_bad_id_and_token_are_rejected(self):
        for key, value in [
            ("version", 2),
            ("registration_id", "../other"),
            ("token_type", "Basic"),
            ("refresh_token", "token\nheader-injection"),
            ("credential_generation", 0),
        ]:
            with self.subTest(key=key):
                payload = copy.deepcopy(self.example)
                payload[key] = value
                self.assertFalse(self.validator.is_valid(payload))


if __name__ == "__main__":
    unittest.main()
