"""Portable Runner v1 vectors; use python -m unittest discover -s tests -p test_execution_contract.py."""
import copy
import hashlib
import json
from pathlib import Path
import unittest

from jsonschema import Draft202012Validator
from jsonschema.exceptions import ValidationError


CONTRACT = Path(__file__).resolve().parents[1] / "contracts" / "v1"


def parse_exact_object(data):
    def pairs(items):
        result = {}
        for key, value in items:
            if key in result:
                raise ValueError("duplicate JSON object key")
            result[key] = value
        return result

    def bad_number(value):
        raise ValueError("non-JSON number: " + value)

    return json.loads(data, object_pairs_hook=pairs, parse_constant=bad_number)


class ExecutionContractTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        schema = json.loads((CONTRACT / "execution.schema.json").read_text())
        Draft202012Validator.check_schema(schema)
        cls.wire = Draft202012Validator(schema)
        cls.descriptor = Draft202012Validator(
            {"$schema": schema["$schema"], "$defs": schema["$defs"], "$ref": "#/$defs/request"}
        )
        cls.vectors = json.loads((CONTRACT / "execution-fixtures.json").read_text())

    def validate(self, envelope):
        self.wire.validate(envelope)
        if envelope["type"] != "job_offer":
            return None

        data = envelope["request_json"]
        actual = hashlib.sha256(data.encode("utf-8")).hexdigest()
        if actual != envelope["request_sha256"]:
            raise ValueError("request digest mismatch")
        descriptor = parse_exact_object(data)
        self.descriptor.validate(descriptor)
        return descriptor

    def test_all_positive_wire_vectors_and_embedded_requests(self):
        for name, example in self.vectors["valid"].items():
            with self.subTest(name=name):
                self.validate(example)

    def test_all_negative_wire_and_embedded_request_vectors(self):
        for example in self.vectors["invalid"]:
            with self.subTest(name=example["name"]):
                wire = copy.deepcopy(self.vectors["valid"][example["base"]])
                if "request_set" in example:
                    descriptor = json.loads(wire["request_json"])
                    descriptor.update(example["request_set"])
                    raw = json.dumps(descriptor, ensure_ascii=False, separators=(",", ":"))
                    wire.update(request_json=raw, request_sha256=hashlib.sha256(raw.encode()).hexdigest())
                wire.update(example.get("set", {}))
                for key in example.get("remove", ()):
                    wire.pop(key)
                with self.assertRaises((ValueError, ValidationError)):
                    self.validate(wire)

    def test_hash_is_of_exact_utf8_and_not_a_reencoded_object(self):
        envelope = copy.deepcopy(self.vectors["valid"]["api_lease"])
        descriptor = self.validate(envelope)
        envelope["request_json"] = json.dumps(descriptor, sort_keys=True)
        with self.assertRaisesRegex(ValueError, "request digest mismatch"):
            self.validate(envelope)

    def test_rejects_duplicate_inner_keys_even_if_hash_matches(self):
        envelope = copy.deepcopy(self.vectors["valid"]["api_lease"])
        raw = envelope["request_json"][:-1] + ',"mode":"api_inference"}'
        envelope.update(request_json=raw, request_sha256=hashlib.sha256(raw.encode()).hexdigest())
        with self.assertRaisesRegex(ValueError, "duplicate JSON object key"):
            self.validate(envelope)


    def test_scoped_poll_contract(self):
        schema = json.loads((CONTRACT / "transport.schema.json").read_text())
        validator = Draft202012Validator({"$defs": schema["$defs"], "$ref": "#/$defs/poll_request"})
        legacy = {"version": 1, "registration_id": "reg"}
        validator.validate(legacy)
        validator.validate({**legacy, "profiles": [{"profile": "coding", "driver": "codex", "model": "*"}]})
        for profiles in ([], None, [{"profile": "../bad", "driver": "codex", "model": "*"}]):
            self.assertFalse(validator.is_valid({**legacy, "profiles": profiles}))
