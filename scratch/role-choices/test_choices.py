import unittest
from copy import deepcopy

from choices import ROLE, resolve


class Choices(unittest.TestCase):
    def setUp(self):
        self.role = deepcopy(ROLE)
        self.values = {"tier": "quick", "location": "local"}

    def test_independent_choices(self):
        for tier in ("quick", "deep"):
            for location in ("local", "remote"):
                result = resolve(self.role, {"tier": tier, "location": location})
                self.assertEqual(result["model"], ROLE["model"]["choices"][tier])
                self.assertEqual(
                    result["workspace"], ROLE["workspace"]["choices"][location]
                )

    def test_unknown_or_missing_inputs(self):
        for values in (
            dict(self.values, tier="mock:small"),
            dict(self.values, location="other"),
            dict(self.values, extra=True),
            {"tier": "quick"},
        ):
            with self.subTest(values=values), self.assertRaises(ValueError):
                resolve(self.role, values)

    def test_bad_unselected_model(self):
        self.role["model"]["choices"]["deep"]["config"]["reasoning"] = "yes"
        with self.assertRaisesRegex(ValueError, "model.choices.deep.config.reasoning"):
            resolve(self.role, self.values)

    def test_unknown_unselected_workspace(self):
        self.role["workspace"]["choices"]["remote"]["name"] = "mock:small"
        with self.assertRaisesRegex(ValueError, "remote: unknown workspace"):
            resolve(self.role, self.values)

    def test_extra_unselected_workspace_config(self):
        self.role["workspace"]["choices"]["remote"]["config"]["extra"] = True
        with self.assertRaisesRegex(ValueError, "remote.config"):
            resolve(self.role, self.values)

    def test_choice_keys_must_match_enum(self):
        choices = self.role["model"]["choices"]
        choices["typo"] = choices.pop("deep")
        with self.assertRaisesRegex(ValueError, "model.choices"):
            resolve(self.role, self.values)

    def test_unknown_selector(self):
        self.role["workspace"]["parameter"] = "typo"
        with self.assertRaisesRegex(ValueError, "unknown parameter"):
            resolve(self.role, self.values)
