#!/usr/bin/env python3
"""Stride session-log analyzer (handoff G2).

Extracts the facts a compatibility decision needs from one Stride session log:
  - the last native fault record (variant + stable label, pc, insn, region,
    registers, or the exact failing Bionic/process ABI call),
  - unresolved DT_NEEDED lists and unresolved relocation symbols,
  - missing Java classes/methods and REFLECT_* fail-closed diagnostics,
  - the resident-byte high-water (guest_resident_bytes / released_bytes),
  - jetsam/crash indicators (unclean session markers),
and prints a per-session verdict compatible with COMPATIBILITY.md states.

Usage:
  python3 scripts/analyze_session_log.py <session-log-file>
  python3 scripts/analyze_session_log.py --self-test

The analyzer is deliberately tolerant about line formats (prefixes differ
between the Rust diagnostics dump and the Swift session log wrapper) but only
matches exact diagnostic codes and label strings emitted by the runtime.
"""
import re
import sys

FAULT_RE = re.compile(
    r"(?P<variant>\w+)\s*\[(?P<label>[A-Z_]+)\]\s*at\s*pc=(?P<pc>0x[0-9a-fA-F]+)"
    r"\s+insn=(?P<insn>\S+)\s+region=\[(?P<region>[^\]]*)\]"
    r"\s*\|\s*(?P<detail>[^|]*?)\s*\|\s*(?P<registers>x0=.*)"
)
ABI_FAULT_RE = re.compile(
    r"(Bionic|process) ABI call (?P<call>\d+) failed: (?P<reason>.*?)\s*(?:\||$)"
)
MISSING_DEPS_RE = re.compile(
    r"NATIVE_DEPENDENCIES_MISSING.*?dependencies?: (?P<names>[\w.\-+/ ]+)$"
)
DEP_LINE_RE = re.compile(r"unloaded DT_NEEDED dependencies: (?P<names>[\w.,\-+/ ]+)$")
UNRESOLVED_RELOC_RE = re.compile(r"(?P<soname>[\w.\-+/]+\.so): unresolved relocation symbol (?P<symbol>\S+)")
MISSING_CLASS_RE = re.compile(r"MISSING_CLASS[^A-Za-z]*(?P<class>L?[\w/$.]+;?)", re.I)
MISSING_METHOD_RE = re.compile(r"MISSING_METHOD[^A-Za-z]*(?P<target>[\w/$;.\(\)\[\]]+)", re.I)
REFLECT_RE = re.compile(r"(REFLECT_[A-Z_]+)")
RESIDENT_RE = re.compile(r"guest_resident_bytes=(?P<bytes>\d+)")
RELEASED_RE = re.compile(r"released_bytes=(?P<bytes>\d+)")
JETSAM_RE = re.compile(r"jetsam|memorystatus|per-process-limit|0x70protection", re.I)
UNCLEAN_RE = re.compile(r"unclean|previous session did not end cleanly|recovery diagnostic", re.I)
READY_RE = re.compile(r"SHARED_NATIVE_PROCESS_READY")
STAGING_RELEASED_RE = re.compile(r"NATIVE_STAGING_IMAGES_RELEASED")


def analyze(lines):
    """Returns a dict of extracted facts; every field is a list or None."""
    facts = {
        "faults": [],
        "abi_faults": [],
        "missing_dependencies": set(),
        "unresolved_relocations": {},
        "missing_classes": set(),
        "missing_methods": set(),
        "reflect_codes": set(),
        "resident_bytes": [],
        "released_bytes": [],
        "jetsam_indicators": 0,
        "unclean_session": False,
        "process_ready": False,
        "staging_released": False,
    }
    for line in lines:
        fault = FAULT_RE.search(line)
        if fault:
            facts["faults"].append(fault.groupdict())
        abi = ABI_FAULT_RE.search(line)
        if abi:
            facts["abi_faults"].append(abi.groupdict())
        deps = MISSING_DEPS_RE.search(line) or DEP_LINE_RE.search(line)
        if deps:
            facts["missing_dependencies"].update(
                name.strip() for name in deps.group("names").split(",") if name.strip()
            )
        reloc = UNRESOLVED_RELOC_RE.search(line)
        if reloc:
            facts["unresolved_relocations"].setdefault(reloc.group("soname"), set()).add(
                reloc.group("symbol")
            )
        klass = MISSING_CLASS_RE.search(line)
        if klass:
            facts["missing_classes"].add(klass.group("class"))
        method = MISSING_METHOD_RE.search(line)
        if method:
            facts["missing_methods"].add(method.group("target"))
        reflect = REFLECT_RE.search(line)
        if reflect:
            facts["reflect_codes"].add(reflect.group(1))
        resident = RESIDENT_RE.search(line)
        if resident:
            facts["resident_bytes"].append(int(resident.group("bytes")))
        released = RELEASED_RE.search(line)
        if released:
            facts["released_bytes"].append(int(released.group("bytes")))
        if JETSAM_RE.search(line):
            facts["jetsam_indicators"] += 1
        if UNCLEAN_RE.search(line):
            facts["unclean_session"] = True
        if READY_RE.search(line):
            facts["process_ready"] = True
        if STAGING_RELEASED_RE.search(line):
            facts["staging_released"] = True
    return facts


def verdict(facts):
    """Suggest a COMPATIBILITY.md state from the extracted facts."""
    if facts["faults"] or facts["abi_faults"]:
        return "broken"
    if facts["unclean_session"] or facts["jetsam_indicators"]:
        return "broken (session terminated abnormally - see indicators)"
    if facts["missing_dependencies"] or facts["unresolved_relocations"]:
        return "broken (native linking incomplete)"
    if facts["missing_classes"] or facts["missing_methods"] or facts["reflect_codes"]:
        return "launches-or-broken depends on whether the missing Java surface is startup-critical; check the log's last activity lifecycle lines"
    return "insufficient evidence in this log - no faults and no missing-symbol records found"


def report(facts, path=None):
    out = []
    title = f"Stride session log analysis{f' — {path}' if path else ''}"
    out.append(title)
    out.append("=" * len(title))

    if facts["faults"]:
        last = facts["faults"][-1]
        out.append("")
        out.append("LAST NATIVE FAULT (drives the next fix):")
        out.append(f"  label     : {last['label']}")
        out.append(f"  variant   : {last['variant']}")
        out.append(f"  pc        : {last['pc']}  insn: {last['insn']}")
        out.append(f"  region    : [{last['region']}]")
        out.append(f"  detail    : {last['detail'].strip()}")
        out.append(f"  registers : {last['registers'].strip()[:160]}...")
        out.append(f"  (total fault records: {len(facts['faults'])})")
    elif facts["abi_faults"]:
        last = facts["abi_faults"][-1]
        out.append("")
        out.append("LAST RUNTIME ABI FAILURE (drives the next fix):")
        out.append(f"  call id : {last['call']}")
        out.append(f"  reason  : {last['reason']}")
    else:
        out.append("")
        out.append("No native fault records found in this log.")

    if facts["abi_faults"]:
        out.append("")
        out.append(f"ABI failure records: {len(facts['abi_faults'])} (first: call {facts['abi_faults'][0]['call']})")

    if facts["missing_dependencies"]:
        out.append("")
        out.append("UNRESOLVED DT_NEEDED (native process cannot be built until provided):")
        for name in sorted(facts["missing_dependencies"]):
            out.append(f"  - {name}")

    if facts["unresolved_relocations"]:
        out.append("")
        out.append("UNRESOLVED RELOCATION SYMBOLS (top 10):")
        ranked = sorted(facts["unresolved_relocations"].items(),
                        key=lambda item: -len(item[1]))
        for soname, symbols in ranked[:10]:
            out.append(f"  {soname}: {len(symbols)} symbol(s), e.g. {', '.join(sorted(symbols)[:5])}")

    if facts["missing_classes"] or facts["missing_methods"] or facts["reflect_codes"]:
        out.append("")
        out.append("MISSING JAVA SURFACE:")
        for klass in sorted(facts["missing_classes"])[:15]:
            out.append(f"  - class {klass}")
        for method in sorted(facts["missing_methods"])[:15]:
            out.append(f"  - method {method}")
        for code in sorted(facts["reflect_codes"]):
            out.append(f"  - {code}")

    if facts["resident_bytes"] or facts["released_bytes"]:
        out.append("")
        out.append("MEMORY HIGH-WATER:")
        if facts["resident_bytes"]:
            peak = max(facts["resident_bytes"])
            out.append(f"  guest_resident_bytes peak : {peak} ({peak / 1024 / 1024:.1f} MiB) over {len(facts['resident_bytes'])} report(s)")
        if facts["released_bytes"]:
            total = sum(facts["released_bytes"])
            out.append(f"  staging released          : {total} ({total / 1024 / 1024:.1f} MiB)")

    out.append("")
    out.append(f"Shared native process built : {'yes' if facts['process_ready'] else 'no'}"
               + (f" (staging images released: {'yes' if facts['staging_released'] else 'no'})" if facts["process_ready"] else ""))
    if facts["unclean_session"]:
        out.append("Unclean session markers     : present (previous run did not end cleanly)")
    if facts["jetsam_indicators"]:
        out.append(f"Jetsam-style indicators     : {facts['jetsam_indicators']} line(s)")

    out.append("")
    out.append(f"SUGGESTED STATE: {verdict(facts)}")
    out.append("Update COMPATIBILITY.md only if this log came from a real device session.")
    return "\n".join(out)


SELF_TEST_LOG = """
2026-12-10 11:02:01 [Info] NativeLinker NATIVE_IMAGE_MATERIALIZED Materialized libgame.so (Aarch64, 53215232 bytes, 214 relocations, 4 dependencies)
2026-12-10 11:02:01 [MissingApi] NativeLinker NATIVE_DEPENDENCIES_MISSING libgame.so has 2 unloaded DT_NEEDED dependencies: libcocos2dxa.so, libsomeads.so
2026-12-10 11:02:01 [RuntimeError] NativeExecution SHARED_NATIVE_PROCESS_BUILD_FAILED Could not assemble the complete native dependency graph into one process
2026-12-10 11:02:02 [MissingApi] DexLoader MISSING_CLASS android.support.v7.app.AppCompatActivity
2026-12-10 11:02:02 [MissingApi] DexLoader MISSING_METHOD com.game.StartActivity.onCreate
2026-12-10 11:03:14 [Info] NativeExecution SHARED_NATIVE_PROCESS_READY Built one shared guest address space ... guest_resident_bytes=88014848 (83.9 MiB)
2026-12-10 11:03:14 [Info] NativeExecution NATIVE_STAGING_IMAGES_RELEASED Dropped the linker's per-module staging images ... released_bytes=53215232 (50.7 MiB)
2026-12-10 11:03:15 MemoryOutOfBounds [MEMORY_OUT_OF_BOUNDS] at pc=0x700000012340 insn=0xf9400020 region=[0x700000000000..0x700000036000 r-x] | read of 8 byte(s) at 0x700000010000 (unmapped) | x0=0x700000010000 x1=0x2 x2=0x0 x3=0x0 x8=0x700000010000 x29=0x70000010bf00 lr=0x700000012340 sp=0x70000010c000
2026-12-10 11:03:15 [RuntimeError] NativeExecution SHARED_NATIVE_EXPORT_FAILED shared native export libgame.so!Java_com_game_Main_nativeInit failed: ProcessAbiCallFailed | Bionic ABI call 85 failed: unknown Bionic ABI call ID 85 at pc=0x700000012348
Session ended without a clean end marker; recovery diagnostic will run on next launch.
"""


def self_test():
    facts = analyze(SELF_TEST_LOG.splitlines())
    assert facts["faults"] and facts["faults"][-1]["label"] == "MEMORY_OUT_OF_BOUNDS", facts["faults"]
    assert facts["faults"][-1]["pc"] == "0x700000012340"
    assert "libcocos2dxa.so" in facts["missing_dependencies"]
    assert "libsomeads.so" in facts["missing_dependencies"]
    assert facts["missing_classes"] == {"android.support.v7.app.AppCompatActivity"}
    assert "com.game.StartActivity.onCreate" in facts["missing_methods"]
    assert facts["resident_bytes"] == [88014848]
    assert facts["released_bytes"] == [53215232]
    assert facts["abi_faults"] and facts["abi_faults"][-1]["call"] == "85"
    assert facts["process_ready"] and facts["staging_released"]
    assert facts["unclean_session"]
    assert verdict(facts) == "broken"
    text = report(facts, "self-test")
    assert "LAST NATIVE FAULT" in text and "SUGGESTED STATE: broken" in text
    print("self-test passed")
    print()
    print(text)
    return 0


def main(argv):
    if "--self-test" in argv:
        return self_test()
    if len(argv) != 2:
        print(__doc__)
        return 2
    try:
        with open(argv[1], errors="replace") as handle:
            lines = handle.read().splitlines()
    except OSError as error:
        print(f"cannot read {argv[1]}: {error}", file=sys.stderr)
        return 1
    print(report(analyze(lines), argv[1]))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
