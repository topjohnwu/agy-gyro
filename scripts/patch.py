#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.10"
# dependencies = [
#     "capstone>=5.0",
#     "lief>=0.16",
# ]
# ///
"""Universal dynamic binary patcher for Google Antigravity CLI (`agy`).

Unlocks gated multi-agent features locally across macOS (Mach-O), Linux (ELF),
and Windows (PE32+) on arm64 and x86_64 using LIEF, Capstone, and Go's embedded
`runtime.pclntab`:
  1. `/boost` & `/teamwork` slash command availability predicates
  2. `config.SubagentToolsEnabled` (subagent tools in LLM schema)
  3. `builtin/agents` `.init.func*` subagent predicate closures
  4. `cortex/core/components/config` `fp.IsEnabled` calls for
     `enable-owl-slash-command` and `enable-teamwork-subagent`
"""

from __future__ import annotations

import argparse
from collections.abc import Iterator
from itertools import takewhile
import os
from pathlib import Path
import platform
import shutil
import struct
import subprocess
import sys
import tempfile

import capstone
from capstone import arm64, x86
import lief

TARGET_FLAGS = (b"enable-teamwork-subagent", b"enable-owl-slash-command")
ARCH_MAP = {
    lief.Header.ARCHITECTURES.ARM64: "arm64",
    lief.Header.ARCHITECTURES.X86_64: "x86_64",
}
FORMAT_NAMES = {
    lief.MachO.Binary: "Mach-O 64-bit",
    lief.ELF.Binary: "ELF 64-bit",
    lief.PE.Binary: "PE32+ 64-bit",
}


class AgyBinary:
    """Unified LIEF + Capstone + Go `pclntab` analyzer for `agy` binaries."""

    def __init__(self, path: Path):
        self.data = bytearray(path.read_bytes())
        if len(self.data) < 4:
            raise ValueError("Input file is too small to be a valid executable.")
        lief.logging.disable()
        if lief.MachO.is_fat(str(path)):
            raise ValueError(
                "Universal/Fat Mach-O binaries are not supported; extract a single slice with `lipo` first."
            )

        parsed = lief.parse(str(path))
        if not isinstance(parsed, tuple(FORMAT_NAMES)):
            raise ValueError("Unsupported binary format. Expected 64-bit Mach-O, ELF, or PE32+.")

        hdr = parsed.abstract.header
        if not hdr.is_64 or hdr.endianness != lief.Header.ENDIANNESS.LITTLE:
            raise ValueError("Unsupported binary format: expected 64-bit little-endian executable.")
        if hdr.architecture not in ARCH_MAP:
            raise ValueError(f"Unsupported CPU architecture: {hdr.architecture}")

        self.parsed = parsed
        self.arch = ARCH_MAP[hdr.architecture]
        self.format_name = FORMAT_NAMES[type(parsed)]
        self.cs = (
            capstone.Cs(capstone.CS_ARCH_ARM64, capstone.CS_MODE_ARM)
            if self.arch == "arm64"
            else capstone.Cs(capstone.CS_ARCH_X86, capstone.CS_MODE_64)
        )
        self.cs.detail = True
        self.cs.skipdata = True

        self.text_start = self._resolve_text_start()
        self.funcs: dict[str, int] = {}
        self.func_sizes: dict[int, int] = {}
        self._parse_pclntab()

    def _is_stack_split(self, insn: capstone.CsInsn) -> bool:
        if insn.id == 0:
            return False
        if self.arch == "arm64":
            return insn.mnemonic == "ldr" and insn.op_str == "x16, [x28, #0x10]"
        return insn.mnemonic == "cmp" and "[r14 + 0x10]" in insn.op_str

    def _resolve_text_start(self) -> int:
        if isinstance(self.parsed, lief.MachO.Binary):
            sec = self.parsed.get_section("__text")
            return sec.virtual_address if sec is not None else 0
        if isinstance(self.parsed, lief.PE.Binary):
            sec = self.parsed.get_section(".text")
            return self.parsed.imagebase + (sec.virtual_address if sec is not None else 0)

        # ELF: prefer runtime.text symbol if present, else skip crt1.o stubs before first Go prologue.
        sym = self.parsed.get_symbol("runtime.text")
        if sym is not None and sym.value:
            return sym.value
        sec = self.parsed.get_section(".text")
        if sec is None:
            return self.parsed.header.entrypoint
        scan_len = min(sec.size, 65536, len(self.data) - sec.file_offset)
        blob = bytes(self.data[sec.file_offset : sec.file_offset + scan_len])
        prev: capstone.CsInsn | None = None
        for insn in self.cs.disasm(blob, sec.virtual_address):
            if insn.id == 0:
                prev = None
                continue
            if self._is_stack_split(insn):
                if self.arch == "x86_64" and prev and prev.mnemonic == "lea" and prev.op_str.startswith("r12, [rsp"):
                    return prev.address
                return insn.address
            prev = insn
        return sec.virtual_address

    def va_to_offset(self, va: int | None) -> int | None:
        if va is None or va < 0:
            return None
        if isinstance(self.parsed, lief.PE.Binary):
            rva = va - self.parsed.imagebase
            if rva < 0:
                return None
            sec = self.parsed.section_from_rva(rva)
            if sec is None:
                return None
            rel = rva - sec.virtual_address
            off = sec.offset + rel
            return off if rel < min(sec.virtual_size, sec.sizeof_raw_data) and 0 <= off < len(self.data) else None
        res = self.parsed.virtual_address_to_offset(va)
        return res if isinstance(res, int) and 0 <= res < len(self.data) else None

    def _parse_pclntab(self) -> None:
        candidates: list[tuple[int, int]] = []
        for magic in (b"\xf1\xff\xff\xff", b"\xf0\xff\xff\xff"):
            idx = self.data.find(magic)
            while idx != -1:
                if idx + 72 <= len(self.data):
                    _, _, min_lc, ptr_sz, nfunc, _, _, fn_tab, _, _, _, pcln = struct.unpack_from(
                        "<IHBBQQQQQQQQ", self.data, idx
                    )
                    if (
                        min_lc in (1, 2, 4)
                        and ptr_sz == 8
                        and 1000 < nfunc < 5_000_000
                        and idx + fn_tab < len(self.data)
                        and idx + pcln + 8 * (nfunc + 1) <= len(self.data)
                    ):
                        candidates.append((nfunc, idx))
                idx = self.data.find(magic, idx + 4)

        if not candidates:
            raise ValueError("Could not locate Go runtime.pclntab in binary.")

        _, pcln_off = max(candidates, key=lambda c: c[0])
        _, _, _, _, nfunc, _, text_start, fn_tab, _, _, _, pcln = struct.unpack_from(
            "<IHBBQQQQQQQQ", self.data, pcln_off
        )
        base = text_start or self.text_start
        table_off, names_off = pcln_off + pcln, pcln_off + fn_tab

        for i in range(nfunc):
            entry_off, func_off = struct.unpack_from("<II", self.data, table_off + i * 8)
            if table_off + func_off + 8 > len(self.data):
                continue
            _, name_off = struct.unpack_from("<II", self.data, table_off + func_off)
            start = names_off + name_off
            if start >= len(self.data):
                continue
            end = self.data.find(b"\x00", start)
            if end == -1:
                continue
            name = bytes(self.data[start:end]).decode("ascii", errors="ignore")
            va = base + entry_off
            self.funcs[name] = va
            next_entry = struct.unpack_from("<I", self.data, table_off + (i + 1) * 8)[0]
            if next_entry > entry_off:
                self.func_sizes[va] = next_entry - entry_off

    def disasm(self, va: int, length: int) -> list[capstone.CsInsn]:
        off = self.va_to_offset(va)
        if off is None or off + length > len(self.data):
            return []
        return list(self.cs.disasm(bytes(self.data[off : off + length]), va))

    def read_ascii(self, va: int, max_len: int = 40) -> bytes:
        off = self.va_to_offset(va)
        if off is None:
            return b""
        return bytes(takewhile(lambda b: 32 <= b < 127, self.data[off : off + max_len]))

    def string_ref_indices(self, insns: list[capstone.CsInsn]) -> Iterator[tuple[int, int]]:
        """Yields `(insn_index, target_va)` for PC-relative address loads in `insns`."""
        if self.arch == "arm64":
            adrp_pages: dict[int, tuple[int, int]] = {}
            for idx, insn in enumerate(insns):
                if insn.id == 0:
                    continue
                ops = insn.operands
                if insn.mnemonic == "adrp" and len(ops) == 2:
                    adrp_pages[ops[0].reg] = (insn.address, ops[1].imm)
                    continue
                if (
                    insn.mnemonic == "add"
                    and len(ops) == 3
                    and ops[2].type == arm64.ARM64_OP_IMM
                    and ops[1].reg in adrp_pages
                ):
                    adrp_va, page = adrp_pages[ops[1].reg]
                    if insn.address - adrp_va <= 64:
                        yield idx, page + ops[2].imm
                for reg in insn.regs_access()[1]:
                    adrp_pages.pop(reg, None)
        else:
            for idx, insn in enumerate(insns):
                if insn.id == 0:
                    continue
                if insn.mnemonic == "lea" and len(insn.operands) == 2:
                    src = insn.operands[1]
                    if src.type == x86.X86_OP_MEM and src.mem.base == x86.X86_REG_RIP:
                        yield idx, insn.address + insn.size + src.mem.disp

    def iter_pkg_funcs(self, pkg: str, substr: str = "", default_size: int = 256) -> Iterator[tuple[str, int, list[capstone.CsInsn]]]:
        for name, va in self.funcs.items():
            if name.startswith(pkg) and (not substr or substr in name):
                yield name, va, self.disasm(va, self.func_sizes.get(va, default_size))

    def calls_target(self, insns: list[capstone.CsInsn], target_va: int) -> bool:
        if self.arch == "arm64":
            return any(i.id != 0 and i.mnemonic == "bl" and i.operands and i.operands[0].imm == target_va for i in insns)
        return any(
            i.id != 0 and i.mnemonic == "call" and i.operands and i.operands[0].type == x86.X86_OP_IMM and i.operands[0].imm == target_va
            for i in insns
        )

    def is_valid_go_entry(self, va: int, stub: bytes) -> bool:
        """Sanity-checks that `va` starts with a Go function prologue or already-patched stub."""
        off = self.va_to_offset(va)
        if off is None or off + len(stub) > len(self.data):
            return False
        if self.data[off : off + len(stub)] == stub:
            return True
        insns = self.disasm(va, 16)
        if not insns or insns[0].id == 0:
            return False
        first = insns[0]
        if self._is_stack_split(first):
            return True
        if self.arch == "arm64":
            return first.mnemonic == "str" and first.op_str.startswith("x30, [sp,")
        return (first.mnemonic == "lea" and first.op_str.startswith("r12, [rsp")) or first.mnemonic in ("push", "sub")

    def build_predicate_patch(self, va: int, stub: bytes) -> bytes:
        """Returns `stub`, NOP-padded to a clean instruction boundary on x86_64."""
        off = self.va_to_offset(va)
        if self.arch != "x86_64" or off is None or self.data[off : off + len(stub)] == stub:
            return stub
        covered = 0
        for insn in self.disasm(va, 24):
            covered += insn.size
            if covered >= len(stub):
                break
        return stub + b"\x90" * max(0, covered - len(stub))

    def find_slash_predicates(self) -> list[tuple[str, int]]:
        """Finds `/boost` and `/teamwork` availability predicates in `cortex/slashcommands`."""
        has_builtin = next((va for k, va in self.funcs.items() if k.endswith("slashcommands.hasBuiltinAgents")), None)
        boost_va = next((va for k, va in self.funcs.items() if k.endswith("slashcommands.boostEnabled")), None)
        results: list[tuple[str, int]] = []
        found: set[str] = set()
        if boost_va is not None:
            found.add("boost")
            results.append(("Slash command predicate (/boost)", boost_va))

        for _, va, insns in self.iter_pkg_funcs("google3/third_party/jetski/cortex/slashcommands", "slashcommands.init.func"):
            if len(found) == 2:
                break
            if has_builtin is not None and not self.calls_target(insns, has_builtin):
                continue
            for _, ref_va in self.string_ref_indices(insns):
                s = self.read_ascii(ref_va, 24)
                if "boost" not in found and s.startswith((b"DeepCoder", b"DeepInvestigator")):
                    found.add("boost")
                    results.append(("Slash command predicate (/boost)", va))
                    break
                if "teamwork" not in found and s.startswith(b"teamwork") and not s.startswith(b"teamwork-"):
                    found.add("teamwork")
                    results.append(("Slash command predicate (/teamwork)", va))
                    break
        return results

    def find_subagent_tools_gatekeeper(self) -> int | None:
        """Finds `cortex/config/config.SubagentToolsEnabled`."""
        direct = next((va for k, va in self.funcs.items() if k.endswith("config.SubagentToolsEnabled")), None)
        if direct is not None:
            return direct
        hits = [
            va
            for _, va, insns in self.iter_pkg_funcs("google3/third_party/jetski/cortex/config")
            if self.func_sizes.get(va, 256) <= 512
            and any(self.read_ascii(r, 28).startswith(b"invoke-subagent-config") for _, r in self.string_ref_indices(insns))
        ]
        return hits[0] if len(hits) == 1 else None

    def find_subagent_predicates(self) -> list[tuple[str, int]]:
        """Finds `agents.init.func*` boolean predicate closures for teamwork (and Owl on older builds)."""
        results: list[tuple[str, int]] = []
        seen: set[int] = set()
        for _, va, insns in self.iter_pkg_funcs(
            "google3/third_party/jetski/cortex/customizations/builtin/agents", ".init.func", default_size=512
        ):
            if va in seen:
                continue
            for _, ref_va in self.string_ref_indices(insns):
                s = self.read_ascii(ref_va, 40)
                if s.startswith(TARGET_FLAGS):
                    tag = "teamwork-subagent" if s.startswith(b"enable-teamwork-subagent") else "owl-subagent"
                    results.append((f"Subagent predicate ({tag})", va))
                    seen.add(va)
                    break
        return results

    def find_subagent_feature_calls(self) -> list[tuple[int, bytes, str]]:
        """Finds `fp.IsEnabled` indirect calls in `cortex/core/components/config` for target flags."""
        sites: list[tuple[int, bytes, str]] = []
        seen: set[int] = set()

        for _, _, insns in self.iter_pkg_funcs("google3/third_party/jetski/cortex/core/components/config/", default_size=0x400):
            for idx, ref_va in self.string_ref_indices(insns):
                s = self.read_ascii(ref_va, 32)
                flag = next((f for f in TARGET_FLAGS if s.startswith(f)), None)
                if flag is None:
                    continue
                flag_name = flag.decode("ascii")

                if self.arch == "arm64":
                    for insn in insns[idx + 1 : idx + 12]:
                        if insn.id == 0:
                            continue
                        is_patched = (
                            insn.mnemonic == "mov"
                            and len(insn.operands) == 2
                            and insn.operands[0].type == arm64.ARM64_OP_REG
                            and insn.operands[0].reg == arm64.ARM64_REG_W0
                            and insn.operands[1].type == arm64.ARM64_OP_IMM
                            and insn.operands[1].imm == 1
                        )
                        if insn.mnemonic == "blr" or is_patched:
                            off = self.va_to_offset(insn.address)
                            if off is not None and off not in seen:
                                seen.add(off)
                                sites.append((off, bytes.fromhex("20008052"), f"{flag_name} (mov w0, #1)"))
                            break
                else:
                    for k in range(idx + 1, min(len(insns), idx + 12)):
                        insn = insns[k]
                        if insn.id == 0 or insn.mnemonic != "mov" or len(insn.operands) != 2:
                            continue
                        dst, src = insn.operands
                        if dst.type != x86.X86_OP_REG or src.type != x86.X86_OP_IMM:
                            continue
                        span = 0
                        if dst.reg == x86.X86_REG_EAX and src.imm == 1:
                            nops = sum(1 for _ in takewhile(lambda i: i.id != 0 and i.mnemonic == "nop", insns[k + 1 : k + 4]))
                            if nops >= 2:
                                span = insn.size + nops
                        elif dst.reg == x86.X86_REG_ECX and src.imm == len(flag) and k + 1 < len(insns):
                            nxt = insns[k + 1]
                            if nxt.id != 0 and nxt.mnemonic == "call" and nxt.operands and nxt.operands[0].type == x86.X86_OP_REG:
                                span = insn.size + nxt.size
                        if span:
                            off = self.va_to_offset(insn.address)
                            if off is not None and off not in seen:
                                seen.add(off)
                                patch = b"\xb8\x01\x00\x00\x00" + b"\x90" * (span - 5)
                                sites.append((off, patch, f"{flag_name} (span {span}B: mov eax, 1 + nops)"))
                            break
        return sites

    def strip_pe_authenticode(self) -> None:
        """Clears the invalid PE32+ Authenticode certificate directory and checksum."""
        if not isinstance(self.parsed, lief.PE.Binary):
            return
        cert_dir = self.parsed.data_directory(lief.PE.DataDirectory.TYPES.CERTIFICATE_TABLE)
        if cert_dir is None or cert_dir.size == 0:
            return
        cert_off, cert_sz = cert_dir.rva, cert_dir.size  # SECURITY dir RVA field is a file offset
        pe_off = struct.unpack_from("<I", self.data, 60)[0]
        opt_hdr = pe_off + 24
        if opt_hdr + 152 > len(self.data):
            return
        print(f"[*] Stripping invalid Authenticode signature ({cert_sz:,} bytes)...")
        self.data[opt_hdr + 144 : opt_hdr + 152] = b"\x00" * 8  # PE32+ DataDirectory[4]
        self.data[opt_hdr + 64 : opt_hdr + 68] = b"\x00" * 4    # PE CheckSum
        if cert_off <= len(self.data) and cert_off + cert_sz >= len(self.data) - 16:
            del self.data[cert_off:]


def patch_binary(input_path: Path, output_path: Path) -> None:
    print(f"[*] Reading source binary: {input_path}")
    agy = AgyBinary(input_path)
    print(f"[*] Detected format: {agy.format_name} ({agy.arch})")
    print(f"[*] Parsed {len(agy.funcs):,} Go symbols from runtime.pclntab")

    return_true = bytes.fromhex("200080d2c0035fd6" if agy.arch == "arm64" else "b801000000c3")

    slash_targets = agy.find_slash_predicates()
    if len(slash_targets) < 2:
        raise RuntimeError(f"Expected /boost and /teamwork slash predicates, found {len(slash_targets)}")
    subagent_tools_va = agy.find_subagent_tools_gatekeeper()
    if subagent_tools_va is None:
        raise RuntimeError("Could not locate config.SubagentToolsEnabled.")
    subagent_targets = agy.find_subagent_predicates()
    if not subagent_targets:
        raise RuntimeError("Could not locate builtin subagent predicate closures.")

    predicates: list[tuple[str, int]] = []
    seen_vas: set[int] = set()
    for label, va in [
        *slash_targets,
        ("Subagent tools gatekeeper (SubagentToolsEnabled)", subagent_tools_va),
        *subagent_targets,
    ]:
        if va not in seen_vas:
            seen_vas.add(va)
            predicates.append((label, va))

    print(f"[*] Identified {len(predicates)} predicates to patch:")
    for label, va in predicates:
        off = agy.va_to_offset(va)
        if off is None or off + len(return_true) > len(agy.data):
            raise RuntimeError(f"Cannot map VA {hex(va)} to file offset for {label}")
        if not agy.is_valid_go_entry(va, return_true):
            raise RuntimeError(
                f"Unexpected bytes at {label} ({hex(va)} / off {hex(off)}: {agy.data[off : off + 8].hex()}); "
                "refusing to patch (possible pclntab text_start misalignment)."
            )
        patch_bytes = agy.build_predicate_patch(va, return_true)
        if off + len(patch_bytes) > len(agy.data):
            raise RuntimeError(f"Patch exceeds file bounds at {hex(va)} for {label}")
        print(f"    - {label}: VA={hex(va)} -> FileOffset={hex(off)} ({len(patch_bytes)}B)")
        agy.data[off : off + len(patch_bytes)] = patch_bytes

    call_sites = agy.find_subagent_feature_calls()
    if len(call_sites) < 2:
        raise RuntimeError(f"Expected at least 2 subagent feature check calls, found {len(call_sites)}")
    print(f"[*] Identified {len(call_sites)} subagent feature check calls to patch:")
    for call_off, patch_bytes, desc in call_sites:
        print(f"    - Subagent feature call: FileOffset={hex(call_off)} [{desc}]")
        agy.data[call_off : call_off + len(patch_bytes)] = patch_bytes

    agy.strip_pe_authenticode()

    output_path.parent.mkdir(parents=True, exist_ok=True)
    temp_file = tempfile.NamedTemporaryFile(dir=output_path.parent, delete=False, prefix=".agy_patch_")
    temp_path = Path(temp_file.name)
    try:
        try:
            temp_file.write(agy.data)
            temp_file.flush()
        finally:
            temp_file.close()

        os.chmod(temp_path, os.stat(input_path).st_mode | 0o111)

        if isinstance(agy.parsed, lief.MachO.Binary):
            if platform.system() == "Darwin":
                print("[*] Re-signing binary with macOS ad-hoc signature...")
                try:
                    subprocess.run(["codesign", "-f", "-s", "-", str(temp_path)], check=True, capture_output=True, text=True)
                except subprocess.CalledProcessError as e:
                    raise RuntimeError(f"codesign failed (exit {e.returncode}): {(e.stderr or e.stdout or '').strip()}") from e
            else:
                print(
                    "[!] Warning: Patched a macOS Mach-O binary on a non-macOS host. "
                    "Re-sign on macOS with `codesign -f -s - <binary>` before running.",
                    file=sys.stderr,
                )

        os.replace(temp_path, output_path)
        print(f"[+] Successfully wrote patched binary to: {output_path}")
    except Exception:
        temp_path.unlink(missing_ok=True)
        raise


def main() -> None:
    parser = argparse.ArgumentParser(description="Dynamic binary patcher for Google Antigravity CLI (agy).")
    parser.add_argument("paths", nargs="*", metavar="[input [output]]", help="Defaults to `agy` in PATH (in-place).")
    args = parser.parse_args()
    if len(args.paths) > 2:
        parser.error("expected at most 2 positional arguments: [input [output]]")

    if not args.paths:
        agy_path = shutil.which("agy")
        if not agy_path:
            sys.exit("Error: Could not find 'agy' executable in PATH.")
        input_path = output_path = Path(agy_path).resolve()
    elif len(args.paths) == 1:
        input_path = output_path = Path(args.paths[0]).resolve()
    else:
        input_path, output_path = Path(args.paths[0]).resolve(), Path(args.paths[1]).resolve()

    if not input_path.is_file():
        sys.exit(f"Error: Input file does not exist: {input_path}")
    if output_path.is_dir():
        sys.exit(f"Error: Output path is a directory: {output_path}")

    try:
        patch_binary(input_path, output_path)
    except Exception as err:
        sys.exit(f"[-] Patch failed: {err}")


if __name__ == "__main__":
    main()
