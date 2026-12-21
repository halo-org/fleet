"""Josh's role choice sketch. Python 3, no dependencies."""

import argparse
import json
from copy import deepcopy

ROLE = {
    "parameters": {
        "tier": {"schema": {"type": "string", "enum": ["quick", "deep"]}},
        "location": {"schema": {"type": "string", "enum": ["local", "remote"]}},
    },
    "model": {
        "parameter": "tier",
        "choices": {
            "quick": {"name": "mock:small", "config": {"tokens": 512}},
            "deep": {"name": "mock:large", "config": {"reasoning": True}},
        },
    },
    "workspace": {
        "parameter": "location",
        "choices": {
            "local": {"name": "mock:host", "config": {"directory": "/repo"}},
            "remote": {"name": "mock:cloud", "config": {"region": "west"}},
        },
    },
}

# Closed mock schemas: every listed config field is required.
SCHEMAS = {
    "model": {"mock:small": {"tokens": int}, "mock:large": {"reasoning": bool}},
    "workspace": {"mock:host": {"directory": str}, "mock:cloud": {"region": str}},
}


def fields(path, obj, expected):
    if not isinstance(obj, dict) or obj.keys() != set(expected):
        raise ValueError(f"{path}: expected exactly {sorted(expected)}")


def validate(role):
    fields("role", role, ["parameters", *SCHEMAS])
    parameters = role["parameters"]
    if not isinstance(parameters, dict) or not parameters:
        raise ValueError("expected a nonempty parameter map")
    used = set()
    for kind, components in SCHEMAS.items():
        slot = role[kind]
        fields(kind, slot, ["parameter", "choices"])
        key = slot["parameter"]
        if not isinstance(key, str) or key not in parameters:
            raise ValueError(f"{kind}: unknown parameter {key!r}")
        used.add(key)
        fields(key, parameters[key], ["schema"])
        schema = parameters[key]["schema"]
        fields(key, schema, ["type", "enum"])
        names = schema["enum"]
        if (
            schema["type"] != "string"
            or not isinstance(names, list)
            or not names
            or not all(isinstance(n, str) and n for n in names)
            or len(set(names)) != len(names)
        ):
            raise ValueError(f"{key}: expected a nonempty enum of unique strings")
        fields(f"{kind}.choices", slot["choices"], names)
        for label, branch in slot["choices"].items():
            path = f"{kind}.choices.{label}"
            fields(path, branch, ["name", "config"])
            name = branch["name"]
            if not isinstance(name, str) or name not in components:
                raise ValueError(f"{path}: unknown {kind} {name!r}")
            config = branch["config"]
            fields(f"{path}.config", config, components[name])
            for field, expected in components[name].items():
                if type(config[field]) is not expected:
                    raise ValueError(
                        f"{path}.config.{field}: expected {expected.__name__}"
                    )
    fields("parameters", parameters, used)


def resolve(role, values):
    validate(role)
    fields("values", values, role["parameters"])
    for key, value in values.items():
        if value not in role["parameters"][key]["schema"]["enum"]:
            raise ValueError(f"{key}: unknown choice {value!r}")
    result = {}
    for kind in SCHEMAS:
        slot = role[kind]
        result[kind] = deepcopy(slot["choices"][values[slot["parameter"]]])
    return result


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--tier", default="quick")
    parser.add_argument("--location", default="local")
    parser.add_argument("--broken", action="store_true", help="break the deep branch")
    args = parser.parse_args()
    role = deepcopy(ROLE)
    if args.broken:
        role["model"]["choices"]["deep"]["config"]["reasoning"] = "yes"
    try:
        print(
            json.dumps(
                resolve(role, {"tier": args.tier, "location": args.location}), indent=2
            )
        )
    except ValueError as error:
        parser.error(str(error))
