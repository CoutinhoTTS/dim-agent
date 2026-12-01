"""Validate the mobile protocol examples and compare a candidate's output frames."""

import argparse
import json
from pathlib import Path

from jsonschema import Draft202012Validator, FormatChecker

HERE = Path(__file__).resolve().parent


def read(path):
    return json.loads(path.read_text(encoding="utf-8"))


def check_mobile_page(page):
    rows = page["messages"]
    ids = [row["messageId"] for row in rows]
    order = [(row["orderKey"], row["messageId"]) for row in rows]
    if len(set(ids)) != len(ids) or order != sorted(order):
        raise ValueError("history page must have unique messages in order")
    if page.get("hasMore") and (not ids or page.get("beforeMessageId") != ids[0]):
        raise ValueError("history continuation must equal the first message ID")


def verify(cases, schemas):
    count = 0
    for case in cases:
        pending = {}
        for step in case["steps"]:
            for wire in step.get("reset", []):
                pending = {key: value for key, value in pending.items() if key[0] != wire}
            for entry in step["given"] + step["expect"]:
                wire = entry["wire"]
                kind = entry["schema"]
                frame = entry["frame"]
                try:
                    schemas[wire][kind].validate(frame)
                    if wire == "mobile" and kind in ("LoadReply", "OlderReply"):
                        check_mobile_page(frame["result"])
                    if "id" in frame:
                        key = wire, frame["id"]
                        if "method" in frame:
                            if key in pending:
                                raise ValueError("request ID already outstanding")
                            pending[key] = kind.removesuffix("Request") + "Reply"
                        else:
                            wanted = pending.pop(key)
                            if kind not in (wanted, "ErrorReply"):
                                raise ValueError(f"request expects {wanted}, received {kind}")
                except Exception as exc:
                    raise ValueError(f'{case["case"]} / {step["when"]} / {wire}.{kind}: {exc}') from exc
                count += 1
    return count


def compare(cases, candidate):
    expected = {case["case"]: [[item["frame"] for item in step["expect"]]
                               for step in case["steps"]] for case in cases}
    if expected.keys() != candidate.keys():
        raise ValueError("candidate case names differ from the fixture")
    for name, steps in expected.items():
        if len(candidate[name]) != len(steps):
            raise ValueError(f"{name}: step count differs")
        for index, frames in enumerate(steps):
            actual = candidate[name][index]
            if json.dumps(actual, sort_keys=True) != json.dumps(frames, sort_keys=True):
                raise ValueError(f"{name}, step {index + 1}: output frames differ")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--actual", type=Path, help="JSON object of output frames by case and step")
    args = parser.parse_args()
    validators = {}
    for wire in ("appserver", "mobile"):
        schema = read(HERE / f"{wire}.schema.json")
        Draft202012Validator.check_schema(schema)
        validators[wire] = {
            name: Draft202012Validator({"$ref": f"#/$defs/{name}", "$defs": schema["$defs"]},
                                       format_checker=FormatChecker())
            for name in schema["$defs"]
        }
    cases = read(HERE / "traces.json")
    frames = verify(cases, validators)
    invalid = read(HERE / "invalid-frames.json")
    for sample in invalid:
        validator = validators[sample["wire"]][sample["schema"]]
        if validator.is_valid(sample["frame"]):
            raise ValueError(f'{sample["case"]}: invalid sample was accepted')
    if args.actual:
        compare(cases, read(args.actual))
    print(f"{len(cases)} traces, {frames} frames verified, {len(invalid)} invalid frames rejected")


if __name__ == "__main__":
    main()
