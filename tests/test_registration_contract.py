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


    def test_expanded_heartbeat_preserves_legacy_and_allows_capacity_reduction(self):
        schema = json.loads((self.path / "heartbeat.schema.json").read_text())
        Draft202012Validator.check_schema(schema)
        validator = Draft202012Validator(schema)
        heartbeat = {"version": 1, "registration_id": "controller-registration",
                     "runner_version": "1.0.0", "capacity": 0, "active": 0, "providers": []}
        validator.validate(heartbeat)
        validator.validate({**heartbeat, "capacity": 4, "active": 4})
        validator.validate({**heartbeat, "capacity": 2, "active": 4})
        validator.validate({**heartbeat, "capacity": 0, "active": 4})
        ack = {"version": 1, "registration_id": "controller-registration", "poll_after_seconds": 5}
        validator.validate(ack)
        validator.validate({**ack, "scoped_poll": True})
        self.assertFalse(validator.is_valid({**ack, "scoped_poll": None}))
        for invalid in [{"capacity": 257}, {"active": -1}, {"providers": ["unverified"]}, {"version": 2}]:
            self.assertFalse(validator.is_valid({**heartbeat, **invalid}))


if __name__ == "__main__":
    unittest.main()
