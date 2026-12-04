"""Compare a macOS launchctl print record (stdin) with its plist."""

import json
import pathlib
import plistlib
import re
import sys
from xml.parsers.expat import ExpatError


def loaded_definition(text):
    fields = {}
    sections = {}
    section = None
    for line in text.split("\n"):
        if line.startswith("\t\t"):
            if section:
                sections[section].append(line)
            continue
        field = re.fullmatch(r"\t([^\t]+?) = (.*)", line)
        if not field:
            section = None
        elif field[2] == "{":
            section = field[1]
            sections[section] = []
        else:
            fields[field[1]] = field[2]
            section = None

    calendar = []
    descriptor = None
    for line in sections.get("event triggers", []):
        if line.startswith("\t\t\tstream = "):
            descriptor = {} if line.endswith("com.apple.launchd.calendarinterval") else None
        if descriptor is not None:
            field = re.fullmatch(r'\t{4}"(\w+)" => (\d+)', line)
            if field:
                descriptor[field[1]] = int(field[2])
            if line == "\t\t\t}":
                calendar.append(descriptor)
                descriptor = None

    environment = dict(line[2:].split(" => ", 1) for line in sections.get("environment", []))
    for key in ["OSLogRateLimit", "XPC_SERVICE_NAME"]:
        environment.pop(key, None)
    flags = fields.get("properties", "").split(" | ")
    return {
        "Program": fields.get("program"),
        "ProgramArguments": [line[2:] for line in sections.get("arguments", [])],
        "WorkingDirectory": fields.get("working directory"),
        "StandardOutPath": fields.get("stdout path"),
        "StandardErrorPath": fields.get("stderr path"),
        "StandardInPath": fields.get("stdin path"),
        "EnvironmentVariables": environment,
        "KeepAlive": "keepalive" in flags,
        "RunAtLoad": "runatload" in flags,
        "AbandonProcessGroup": any(flag in flags for flag in ("abandon process group", "abandonprocessgroup")),
        "StartInterval": int(fields.get("run interval", "0").split()[0]),
        "ThrottleInterval": int(fields.get("minimum runtime", "10")),
        "ExitTimeOut": int(fields.get("exit timeout", "5")),
        "StartCalendarInterval": sorted(calendar, key=lambda entry: sorted(entry.items())),
    }, fields.get("path")


def file_definition(path, label, expected):
    raw = pathlib.Path(path).read_bytes()
    try:
        job = plistlib.loads(raw)
    except (plistlib.InvalidFileException, ValueError, ExpatError) as error:
        # The original WhatsApp definition uses literal shell && in XML.
        # Preserve the source bytes and compare the command launchd parsed.
        if not label.endswith(".whatsapp") or b" && " not in raw:
            raise error
        job = plistlib.loads(raw.replace(b" && ", b" &amp;&amp; "))
    unsupported = set(job) - set(expected) - {"Label"}
    if unsupported or job.get("Label") != label or not isinstance(job.get("KeepAlive", False), bool):
        raise ValueError(f"unsupported loaded definition for {label}: keys {sorted(unsupported)} or incorrect Label/KeepAlive")
    arguments = job.get("ProgramArguments", [])
    calendar = job.get("StartCalendarInterval", [])
    return {
        "Program": job.get("Program") or (arguments[0] if arguments else None),
        "ProgramArguments": arguments,
        **{key: job.get(key) for key in ("WorkingDirectory", "StandardOutPath", "StandardErrorPath", "StandardInPath")},
        "EnvironmentVariables": job.get("EnvironmentVariables", {}),
        "KeepAlive": job.get("KeepAlive", False),
        "RunAtLoad": job.get("RunAtLoad", False),
        "AbandonProcessGroup": job.get("AbandonProcessGroup", False),
        "StartInterval": job.get("StartInterval", 0),
        "ThrottleInterval": job.get("ThrottleInterval", 10),
        "ExitTimeOut": job.get("ExitTimeOut", 5),
        "StartCalendarInterval": [calendar] if isinstance(calendar, dict) else sorted(calendar, key=lambda entry: sorted(entry.items())),
    }


def main():
    target, path = sys.argv[1:]
    label = target.rsplit("/", 1)[-1]
    loaded, loaded_path = loaded_definition(sys.stdin.read())
    disk = file_definition(path, label, loaded)
    differences = set(key for key in loaded if loaded[key] != disk[key])
    if loaded_path == path and not differences:
        return 0
    loaded["Path"], disk["Path"] = loaded_path, path
    # LaunchAgent environment values can contain credentials.
    for definition in loaded, disk:
        definition["EnvironmentVariables"] = sorted(definition["EnvironmentVariables"])
    print(f"{label}: loaded job differs from its file in {sorted(differences)}", file=sys.stderr)
    print("loaded " + json.dumps(loaded, sort_keys=True), file=sys.stderr)
    print("file   " + json.dumps(disk, sort_keys=True), file=sys.stderr)
    return 1


if __name__ == "__main__":
    try:
        sys.exit(main())
    except Exception as error:
        sys.exit(f"cannot compare the loaded job with its file: {error}")
