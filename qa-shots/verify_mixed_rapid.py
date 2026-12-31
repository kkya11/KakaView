#!/usr/bin/env python3
"""Rapid mixed-format switching stress test for KakaView (AI/PDF/PSD/TIFF/PNG)."""

import argparse
import ctypes
import ctypes.wintypes as wt
import json
import os
import shutil
import struct
import subprocess
import sys
import tempfile
import time
import zlib
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
MB = 1024 * 1024


class PROCESS_MEMORY_COUNTERS(ctypes.Structure):
    _fields_ = [
        ("cb", wt.DWORD), ("PageFaultCount", wt.DWORD),
        ("PeakWorkingSetSize", ctypes.c_size_t), ("WorkingSetSize", ctypes.c_size_t),
        ("QuotaPeakPagedPoolUsage", ctypes.c_size_t), ("QuotaPagedPoolUsage", ctypes.c_size_t),
        ("QuotaPeakNonPagedPoolUsage", ctypes.c_size_t), ("QuotaNonPagedPoolUsage", ctypes.c_size_t),
        ("PagefileUsage", ctypes.c_size_t), ("PeakPagefileUsage", ctypes.c_size_t),
    ]


class WinMonitor:
    def __init__(self):
        if sys.platform != "win32":
            raise RuntimeError("verify_mixed_rapid.py requires Windows")
        self.user32 = ctypes.WinDLL("user32.dll")
        self.kernel32 = ctypes.WinDLL("kernel32.dll")
        self.psapi = ctypes.WinDLL("psapi.dll")
        self.user32.EnumWindows.argtypes = [ctypes.WINFUNCTYPE(ctypes.c_bool, wt.HWND, wt.LPARAM), wt.LPARAM]
        self.user32.GetWindowThreadProcessId.argtypes = [wt.HWND, ctypes.POINTER(wt.DWORD)]
        self.user32.IsWindowVisible.argtypes = [wt.HWND]
        self.user32.SendMessageTimeoutW.argtypes = [
            wt.HWND, wt.UINT, wt.WPARAM, wt.LPARAM, wt.UINT, wt.UINT, ctypes.POINTER(ctypes.c_size_t)
        ]
        self.user32.SendMessageTimeoutW.restype = wt.LPARAM
        self.user32.ShowWindow.argtypes = [wt.HWND, ctypes.c_int]
        self.kernel32.OpenProcess.argtypes = [wt.DWORD, wt.BOOL, wt.DWORD]
        self.kernel32.OpenProcess.restype = wt.HANDLE
        self.kernel32.CloseHandle.argtypes = [wt.HANDLE]
        self.psapi.GetProcessMemoryInfo.argtypes = [wt.HANDLE, ctypes.c_void_p, wt.DWORD]

    def find_hwnd(self, pid):
        found = []
        cb_type = ctypes.WINFUNCTYPE(ctypes.c_bool, wt.HWND, wt.LPARAM)

        def cb(hwnd, _lparam):
            p = wt.DWORD()
            self.user32.GetWindowThreadProcessId(hwnd, ctypes.byref(p))
            if p.value == pid and self.user32.IsWindowVisible(hwnd):
                found.append(hwnd)
            return True

        self.user32.EnumWindows(cb_type(cb), 0)
        return found[0] if found else None

    def is_responsive(self, hwnd, timeout_ms=500):
        out = ctypes.c_size_t(0)
        ok = self.user32.SendMessageTimeoutW(hwnd, 0x0000, 0, 0, 0x0002, timeout_ms, ctypes.byref(out))
        return bool(ok)

    def memory_mb(self, pid):
        h = self.kernel32.OpenProcess(0x1000, False, pid)
        if not h:
            return None
        try:
            pmc = PROCESS_MEMORY_COUNTERS()
            pmc.cb = ctypes.sizeof(pmc)
            if not self.psapi.GetProcessMemoryInfo(h, ctypes.byref(pmc), pmc.cb):
                return None
            return (pmc.WorkingSetSize / MB, pmc.PagefileUsage / MB, pmc.PeakPagefileUsage / MB)
        finally:
            self.kernel32.CloseHandle(h)


def make_png(path, w, h, seed):
    rows = bytearray()
    for y in range(h):
        row = bytearray()
        for x in range(0, w, 64):
            c = (x // 16 + y // 32 + seed) & 255
            row.extend(bytes((c, (c * 3 + 60) & 255, (y + seed * 11) & 255)) * min(64, w - x))
        rows.append(0)
        rows.extend(row)

    def chunk(tag, data):
        body = tag + data
        return struct.pack(">I", len(data)) + body + struct.pack(">I", zlib.crc32(body) & 0xFFFFFFFF)

    ihdr = struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0)
    path.write_bytes(b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", ihdr) + chunk(b"IDAT", zlib.compress(bytes(rows), 6)) + chunk(b"IEND", b""))


def make_pdf(path, pages, w=1800, h=1350, vector_ops=0):
    objs, page_ids, next_id = {}, [], 2
    for p in range(pages):
        px_w, px_h = w + p * 40, h
        parts = [b"q 0.95 0.96 0.99 rg 0 0 2600 2000 re f Q\n"]
        if vector_ops == 0:
            parts = []
            raw = bytearray()
            for y in range(px_h):
                raw.extend(bytes((y * 255 // px_h, (y * 3 + p * 40) % 256, 220 - (y % 60))) * px_w)
            img_data = zlib.compress(bytes(raw), 6)
            img_id = next_id
            next_id += 1
            objs[img_id] = (
                f"<< /Type /XObject /Subtype /Image /Width {px_w} /Height {px_h} "
                f"/ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /FlateDecode /Length {len(img_data)} >>\nstream\n"
            ).encode() + img_data + b"\nendstream"
            parts.append(f"q {px_w} 0 0 {px_h} 0 0 cm /Im{p} Do Q\n".encode())
            resources = f"<< /XObject << /Im{p} {img_id} 0 R >> >>"
        else:
            resources = "<< >>"
        for i in range(vector_ops):
            x0, y0 = (i * 97 + p * 31) % max(1, px_w - 80), (i * 53 + p * 17) % max(1, px_h - 80)
            parts.append(
                f"{(i * 7 % 255) / 255:.3f} {(i * 13 % 255) / 255:.3f} {(i * 19 % 255) / 255:.3f} rg "
                f"{x0} {y0} m {x0 + 40} {y0 + 70} l {x0 + 75} {y0 + 15} l {x0} {y0} l f\n".encode()
            )
        content_data = zlib.compress(b"".join(parts), 6)
        page_id, content_id = next_id, next_id + 1
        next_id += 2
        page_ids.append(page_id)
        objs[content_id] = f"<< /Length {len(content_data)} /Filter /FlateDecode >>\nstream\n".encode() + content_data + b"\nendstream"
        objs[page_id] = f"<< /Type /Page /Parent 1 0 R /MediaBox [0 0 {px_w} {px_h}] /Resources {resources} /Contents {content_id} 0 R >>".encode()
    kids = " ".join(f"{pid} 0 R" for pid in page_ids)
    objs[1] = f"<< /Type /Pages /Count {pages} /Kids [{kids}] >>".encode()
    objs[next_id] = b"<< /Type /Catalog /Pages 1 0 R >>"
    root_id = next_id
    buf, offsets = bytearray(b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\n"), [0] * (root_id + 1)
    for oid in sorted(objs):
        offsets[oid] = len(buf)
        buf.extend(f"{oid} 0 obj\n".encode() + objs[oid] + b"\nendobj\n")
    xref = len(buf)
    buf.extend(f"xref\n0 {root_id + 1}\n0000000000 65535 f \n".encode())
    for oid in range(1, root_id + 1):
        buf.extend(f"{offsets[oid]:010d} 00000 n \n".encode())
    buf.extend(f"trailer\n<< /Size {root_id + 1} /Root {root_id} 0 R >>\nstartxref\n{xref}\n%%EOF\n".encode())
    path.write_bytes(bytes(buf))


def packbits_row(row, unit=3):
    out, i, n = bytearray(), 0, len(row)
    while i < n:
        if i + unit * 3 <= n and row[i:i + unit] == row[i + unit:i + 2 * unit] == row[i + 2 * unit:i + 3 * unit]:
            run = 1
            while i + (run + 1) * unit <= n and run < 128 and row[i:i + unit] == row[i + run * unit:i + (run + 1) * unit]:
                run += 1
            out.append(257 - run)
            out.extend(row[i:i + unit])
            i += run * unit
        else:
            start, i = i, i + unit
            while i + unit <= n and i - start + unit <= 128 * unit:
                if i + unit * 3 <= n and row[i:i + unit] == row[i + unit:i + 2 * unit] == row[i + 2 * unit:i + 3 * unit]:
                    break
                i += unit
            out.append((i - start) // unit - 1)
            out.extend(row[start:i])
    return bytes(out)


def make_tiff(path, pages, w=4200, h=3000, compress=1):
    rows_per_strip = 64
    all_strips = []
    for p in range(pages):
        page_strips = []
        for y0 in range(0, h, rows_per_strip):
            hh, key = min(rows_per_strip, h - y0), (y0 // rows_per_strip + p * 5) % 17
            row = bytearray(w * 3)
            for x in range(0, w, 128):
                seg = min(128, w - x)
                row[3 * x:3 * (x + seg)] = bytes(((key * 13 + x // 32) & 255, (key * 29) & 255, (x // 16) & 255)) * seg
            rb = bytes(row)
            page_strips.append(rb * hh if compress == 1 else packbits_row(rb, 3) * hh)
        all_strips.append(page_strips)
    num_entries = 9
    ifd_bytes = 2 + 12 * num_entries + 4
    ifd_offsets = [8 + i * ifd_bytes for i in range(pages)]
    per_page_arrays = 8 * len(all_strips[0]) + 8
    data_pos = 8 + pages * ifd_bytes + pages * per_page_arrays
    buf = bytearray(b"II*\x00" + struct.pack("<I", ifd_offsets[0])) + bytearray(data_pos - 8)
    array_pos = 8 + pages * ifd_bytes
    for p, strips in enumerate(all_strips):
        offsets_pos = array_pos
        counts_pos = array_pos + 4 * len(strips)
        bits_pos = array_pos + 8 * len(strips)
        array_pos += per_page_arrays
        strip_offsets, strip_counts = [], []
        for s in strips:
            strip_offsets.append(data_pos)
            strip_counts.append(len(s))
            buf.extend(s)
            data_pos += len(s)
            if data_pos % 2:
                buf.append(0)
                data_pos += 1
        struct.pack_into(f"<{len(strip_offsets)}I", buf, offsets_pos, *strip_offsets)
        struct.pack_into(f"<{len(strip_counts)}I", buf, counts_pos, *strip_counts)
        struct.pack_into("<HHH", buf, bits_pos, 8, 8, 8)
        ifd = bytearray(struct.pack("<H", num_entries))
        tags = [
            (256, 4, 1, w), (257, 4, 1, h), (258, 3, 3, bits_pos),
            (259, 3, 1, compress), (262, 3, 1, 2), (273, 4, len(strip_offsets), offsets_pos),
            (277, 3, 1, 3), (278, 4, 1, rows_per_strip), (279, 4, len(strip_counts), counts_pos),
        ]
        for tag, typ, count, val in tags:
            ifd.extend(struct.pack("<HHII", tag, typ, count, val))
        next_ifd = ifd_offsets[p + 1] if p + 1 < pages else 0
        ifd.extend(struct.pack("<I", next_ifd))
        off = ifd_offsets[p]
        buf[off:off + ifd_bytes] = ifd
    path.write_bytes(bytes(buf))


def make_psd(path, w, h, layer_count=16):
    lw = lh = 64
    ch_bytes = struct.pack(">H", 0) + bytes(lw * lh)
    records, channel_blocks = bytearray(), bytearray()
    for i in range(layer_count):
        x0, y0 = (i * 37) % max(1, w - lw), (i * 53) % max(1, h - lh)
        records.extend(struct.pack(">IIIIH", y0, x0, y0 + lh, x0 + lw, 3))
        for cid in (0, 1, 2):
            records.extend(struct.pack(">hI", cid, len(ch_bytes)))
        raw_name = f"L{i}".encode()
        pascal = bytes([len(raw_name)]) + raw_name + b"\x00" * (4 - (1 + len(raw_name)) % 4)
        extra = struct.pack(">II", 0, 0) + pascal
        records.extend(b"8BIMnorm" + struct.pack(">BBBBI", 255, 0, 0, 0, len(extra)) + extra)
        channel_blocks.extend(ch_bytes * 3)
    info = struct.pack(">h", layer_count) + bytes(records) + bytes(channel_blocks)
    info += b"\x00" if len(info) % 2 else b""
    layer_mask = struct.pack(">I", len(info)) + info + struct.pack(">I", 0)
    merged_planes = bytearray(w * h * 3)
    for c in range(3):
        plane, row = memoryview(merged_planes)[c * w * h:(c + 1) * w * h], bytes((x // 8 + c * 70) % 256 for x in range(w))
        for y in range(h):
            plane[y * w:(y + 1) * w] = row
    header = b"8BPS" + struct.pack(">H", 1) + b"\x00" * 6 + struct.pack(">HIIHH", 3, h, w, 8, 3)
    path.write_bytes(header + b"\x00" * 8 + struct.pack(">I", len(layer_mask)) + layer_mask + b"\x00\x00" + bytes(merged_planes))


def make_synthetic_folder(folder):
    folder.mkdir(parents=True, exist_ok=True)
    make_pdf(folder / "00_multi_a.pdf", pages=4, w=1800, h=1350)
    make_psd(folder / "01_layers_a.psd", 2000, 2000, layer_count=16)
    make_pdf(folder / "02_compat_ai_a.ai", pages=4, w=2200, h=1600, vector_ops=3500)
    make_tiff(folder / "03_multi_a.tif", pages=2, w=4200, h=3000, compress=1)
    make_png(folder / "04_photo_a.png", 1400, 1000, seed=3)
    make_pdf(folder / "05_multi_b.pdf", pages=3, w=1600, h=1200)
    make_psd(folder / "06_layers_b.psd", 2400, 1800, layer_count=24)
    make_tiff(folder / "07_rle_b.tiff", pages=3, w=4200, h=3000, compress=32773)
    make_pdf(folder / "08_compat_ai_b.ai", pages=4, w=2200, h=1600, vector_ops=3500)
    make_png(folder / "09_photo_b.png", 1600, 1200, seed=9)
    make_psd(folder / "10_layers_c.psd", 1500, 1200, layer_count=12)
    make_tiff(folder / "11_multi_c.tiff", pages=2, w=4300, h=3100, compress=1)
    make_pdf(folder / "12_compat_ai_c.ai", pages=4, w=2200, h=1600, vector_ops=3500)
    make_png(folder / "13_photo_c.png", 1200, 900, seed=15)
    return folder


def submit_batch(qa_dir, name, lines):
    txt = qa_dir / f"batch_{name}.txt"
    ack = qa_dir / f"batch_{name}.ack"
    tmp = qa_dir / f"batch_{name}.tmp"
    for p in (txt, ack):
        if p.exists():
            p.unlink()
    tmp.write_text("\n".join(lines) + "\n", encoding="utf-8")
    os.replace(tmp, txt)
    return ack


def fmt_exit(code):
    return f"{code} (0x{(code & 0xFFFFFFFF):08X})"


def run_stress(args):
    dist_exe = REPO / "dist" / "KakaView" / "kakaview.exe"
    rel_exe = REPO / "target" / "release" / "kakaview.exe"
    exe = Path(args.exe).resolve() if args.exe else (dist_exe if dist_exe.is_file() else rel_exe)
    if not exe.is_file():
        print(f"ERROR: executable not found: {exe}", flush=True)
        return 2

    synth_folder = None
    if args.folder:
        folder = Path(args.folder).resolve()
        if not folder.is_dir():
            print(f"ERROR: folder not found: {folder}", flush=True)
            return 2
    else:
        folder = (REPO / "target" / "tmp" / "mixed_synth").resolve()
        synth_folder = folder
        print(f"Generating synthetic mixed folder: {folder}", flush=True)
        t_gen = time.monotonic()
        make_synthetic_folder(folder)
        print(f"Synthetic files generated in {time.monotonic() - t_gen:.2f}s ({len(list(folder.iterdir()))} files)", flush=True)

    work = Path(tempfile.mkdtemp(prefix="kv_mixed_rapid_"))
    qa_dir, cfg_dir, tmp_dir = work / "qa", work / "cfg", work / "temp"
    for d in (qa_dir, cfg_dir, tmp_dir):
        d.mkdir(parents=True)
    cfg = {"thumb_open": True, "auto_context_menu": False, "auto_check_update": False, "confirm_delete": False}
    (cfg_dir / "config.json").write_text(json.dumps(cfg), encoding="utf-8")

    env = dict(os.environ)
    env.pop("KAKAVIEW_PERF", None)
    env.update({
        "KAKAVIEW_QA_DIR": str(qa_dir),
        "KAKAVIEW_CONFIG_DIR": str(cfg_dir),
        "KAKAVIEW_ISOLATED": "1",
        "TEMP": str(tmp_dir),
        "TMP": str(tmp_dir),
    })
    mon = WinMonitor()
    t_launch = time.monotonic()
    proc = subprocess.Popen([str(exe), "--isolated", str(folder)], env=env, cwd=str(work))
    peak_ws = peak_commit = peak_sys_commit = 0.0
    crashes, hangs, failures, slow_files = [], [], [], []
    rounds_run, slow_rounds, max_round_time = 0, 0, 0.0
    clean_quit = False
    seen_files, file_info, ext_ok = {}, {}, {}
    round_times = []

    def sample_mem():
        nonlocal peak_ws, peak_commit, peak_sys_commit
        m = mon.memory_mb(proc.pid)
        if m:
            ws, commit, sys_commit = m
            peak_ws, peak_commit, peak_sys_commit = max(peak_ws, ws), max(peak_commit, commit), max(peak_sys_commit, sys_commit)
        return m

    def poll_batch(ack, name, deadline_secs, hang_watch=True):
        t0 = time.monotonic()
        hwnd = mon.find_hwnd(proc.pid)
        unresponsive_streak, last_win_check, unresponsive_since = 0, 0.0, None
        while time.monotonic() - t0 < deadline_secs:
            code = proc.poll()
            if code is not None:
                crashes.append(f"process exited during {name} with code {fmt_exit(code)}")
                return None, time.monotonic() - t0
            sample_mem()
            now = time.monotonic()
            if not hwnd:
                hwnd = mon.find_hwnd(proc.pid)
            if hang_watch and hwnd and now - last_win_check >= 1.0:
                last_win_check = now
                if not mon.is_responsive(hwnd, 500):
                    unresponsive_streak += 1
                    if unresponsive_since is None:
                        unresponsive_since = time.monotonic()
                    hung_for = time.monotonic() - unresponsive_since
                    if unresponsive_streak > 2 or hung_for > args.max_round_secs:
                        hangs.append(f"{name}: main window unresponsive (streak={unresponsive_streak}, hung_for={hung_for:.2f}s, batch_t={now - t0:.2f}s)")
                        return None, time.monotonic() - t0
                else:
                    unresponsive_streak, unresponsive_since = 0, None
            if ack.exists():
                try:
                    data = json.loads(ack.read_text(encoding="utf-8"))
                except (json.JSONDecodeError, OSError):
                    time.sleep(0.025)
                    continue
                return data, time.monotonic() - t0
            time.sleep(0.025)
        return None, time.monotonic() - t0

    print(f"EXE: {exe}\nFolder: {folder}\nPID: {proc.pid}", flush=True)
    try:
        hwnd = None
        t_start = time.monotonic()
        while time.monotonic() - t_start < 25 and proc.poll() is None:
            hwnd = mon.find_hwnd(proc.pid)
            sample_mem()
            if hwnd:
                break
            time.sleep(0.2)
        if hwnd:
            mon.user32.ShowWindow(hwnd, 9)
        init_ack = submit_batch(qa_dir, "init", ["sleep 800"])
        init_data, init_dt = poll_batch(init_ack, "init", min(args.timeout_secs, 60))
        if init_data is None:
            failures.append(f"initial load did not complete (dt={init_dt:.1f}s, exit={proc.poll()})")
        else:
            print(f"init ok: dt={init_dt:.2f}s file={init_data.get('file')} lw={init_data.get('lw')} lh={init_data.get('lh')} err={init_data.get('err')!r}", flush=True)
            fname = init_data.get("file") or ""
            seen_files[fname] = seen_files.get(fname, 0) + 1
            file_info[fname] = (init_data.get("lw"), init_data.get("lh"), init_data.get("err"))

        if synth_folder is not None and not failures:
            print("Checking synthetic samples decode (Ctrl+Right steps across files):", flush=True)
            sample_ok = {}
            expected_names = {p.name for p in synth_folder.iterdir() if p.is_file()}
            for step in range(len(expected_names) + 1):
                ack = submit_batch(qa_dir, f"check_{step}", ["key ctrl+Right", "wait_idle 4000"])
                d, dt = poll_batch(ack, f"check_{step}", min(args.timeout_secs, 45))
                if d is None:
                    failures.append(f"synthetic sample check step {step} failed (dt={dt:.1f}s, exit={proc.poll()})")
                    break
                fn, err, lw = d.get("file", ""), d.get("err") or "", d.get("lw") or 0
                sample_ok[fn] = lw > 0 and not err
                print(f"  sample step {step}: file={fn} lw={lw}x{d.get('lh')} dt={dt:.2f}s err={err!r}", flush=True)
            bad_samples = sorted([f for f, good in sample_ok.items() if not good] + list(expected_names - set(sample_ok)))
            if bad_samples:
                failures.append(f"synthetic samples failed to decode cleanly or were skipped: {bad_samples}")
            ack = submit_batch(qa_dir, "rewind", ["key ctrl+Left"])
            poll_batch(ack, "rewind", 15)

        patterns = [
            ["key ctrl+Right", "key Right", "key ctrl+Right", "key Right"],
            ["key Right", "key Right", "key ctrl+Right", "key Right"],
            ["key ctrl+Right", "key ctrl+Right", "key Right", "key ctrl+Right"],
            ["key Right", "key ctrl+Right", "key Right", "key Right"],
        ]
        for r in range(1, args.rounds + 1):
            if crashes or hangs or proc.poll() is not None:
                break
            if args.timeout_secs > 0 and time.monotonic() - t_launch > args.timeout_secs:
                hangs.append(f"overall timeout {args.timeout_secs}s exceeded after {rounds_run} rounds")
                break
            pat = patterns[(r - 1) % len(patterns)]
            keys = [pat[i % len(pat)] for i in range(args.keys_per_round)]
            lines = [item for k in keys for item in (([k, f"sleep {args.interval_ms}"] if args.interval_ms > 0 else [k]))]
            ack = submit_batch(qa_dir, f"round_{r}", lines)
            remaining = max(5.0, args.timeout_secs - (time.monotonic() - t_launch)) if args.timeout_secs > 0 else 90.0
            batch_deadline = min(remaining, max(30.0, args.max_round_secs * 5))
            data, dt = poll_batch(ack, f"round_{r}", batch_deadline)
            rounds_run += 1
            max_round_time = max(max_round_time, dt)
            sample_mem()
            if data is None:
                if proc.poll() is not None:
                    crashes.append(f"process exited during round {r} with code {fmt_exit(proc.poll())}")
                elif not hangs:
                    hangs.append(f"round {r} timed out after {dt:.2f}s without ack (stall > {batch_deadline:.0f}s)")
                fname, err, extra = "<no-ack>", "", ""
            else:
                fname, err = data.get("file") or "<empty>", data.get("err") or ""
                seen_files[fname] = seen_files.get(fname, 0) + 1
                file_info[fname] = (data.get("lw"), data.get("lh"), err)
                ext = Path(fname).suffix.lower() or "<none>"
                if data.get("lw", 0) and not err:
                    ext_ok[ext] = ext_ok.get(ext, 0) + 1
                extra = f" lw={data.get('lw')}x{data.get('lh')} pending={data.get('pending')}" + (f" err={err!r}" if err else "")

            flag = ""
            if dt > args.max_round_secs:
                slow_rounds += 1
                slow_files.append((r, round(dt, 2), fname, err))
                flag = f" SLOW(>{args.max_round_secs}s)"
            if peak_commit > args.max_commit_mb:
                flag += f" COMMIT>{args.max_commit_mb}MB"
            print(f"round {r}: dt={dt:.2f}s file={fname}{extra} peakWS={peak_ws:.0f}MB peakCommit={peak_commit:.0f}MB{flag}", flush=True)
            if dt >= batch_deadline:
                break

        if proc.poll() is None and not crashes:
            q_ack = submit_batch(qa_dir, "quit", ["quit"])
            tq = time.monotonic()
            try:
                proc.wait(timeout=20)
                clean_quit = proc.returncode == 0
                if proc.returncode != 0:
                    crashes.append(f"process exited during quit with code {fmt_exit(proc.returncode)}")
                else:
                    print(f"quit clean: dt={time.monotonic() - tq:.2f}s (ack_written={q_ack.exists()})", flush=True)
            except subprocess.TimeoutExpired:
                hangs.append("process did not exit within 20s after quit batch (hung exit)")
                print("quit FAILED: process still running after 20s; killing", flush=True)
        elif proc.poll() is not None and not crashes:
            crashes.append(f"process exited prematurely with code {fmt_exit(proc.returncode)}")
    finally:
        if proc.poll() is None:
            proc.kill()
            try:
                proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                proc.terminate()
        panic_log = tmp_dir / "kakaview-panic.log"
        if panic_log.exists():
            try:
                crashes.append(f"kakaview-panic.log written: {panic_log.read_text(encoding='utf-8', errors='replace')[:400]}")
            except OSError:
                pass
        shutil.rmtree(work, ignore_errors=True)

    if peak_commit > args.max_commit_mb:
        failures.append(f"peak commit {peak_commit:.0f}MB exceeded budget {args.max_commit_mb:.0f}MB")
    if slow_rounds:
        failures.append(f"{slow_rounds} slow round(s) exceeded {args.max_round_secs}s")

    print("\n=== SUMMARY ===", flush=True)
    print(f"exe: {exe}", flush=True)
    print(f"rounds run: {rounds_run}/{args.rounds}, slow rounds: {slow_rounds}, max round time: {max_round_time:.2f}s", flush=True)
    print(f"peak working set: {peak_ws:.0f} MB, peak commit (PagefileUsage): {peak_commit:.0f} MB, peak PeakPagefileUsage: {peak_sys_commit:.0f} MB", flush=True)
    print(f"distinct files at ack: {len(seen_files)} (extensions ok: {ext_ok})", flush=True)
    if synth_folder is not None:
        exts_seen = {Path(f).suffix.lower() for f in seen_files if file_info.get(f, (0, 0, ''))[0]}
        print(f"synthetic extensions confirmed decoded (lw>0): {sorted(exts_seen)}", flush=True)
    err_files = {f: info[2] for f, info in file_info.items() if info[2]}
    if err_files:
        print(f"files with non-empty ack err ({len(err_files)}): {err_files}", flush=True)
    if slow_files:
        print("slow rounds detail:", flush=True)
        for item in slow_files:
            print(f"  round {item[0]}: dt={item[1]}s file={item[2]} err={item[3]!r}", flush=True)
    print(f"clean quit: {clean_quit}, crashes: {len(crashes)}, hangs: {len(hangs)}", flush=True)
    for msg in crashes:
        print(f"  CRASH: {msg}", flush=True)
    for msg in hangs:
        print(f"  HANG: {msg}", flush=True)
    for msg in failures:
        print(f"  FAIL: {msg}", flush=True)

    ok = (
        rounds_run == args.rounds
        and slow_rounds == 0
        and peak_commit <= args.max_commit_mb
        and not crashes
        and not hangs
        and clean_quit
        and not failures
    )
    print("RESULT: " + ("PASS" if ok else "FAIL"), flush=True)
    return 0 if ok else 1


def main():
    if sys.stdout.encoding and sys.stdout.encoding.lower() != "utf-8":
        sys.stdout.reconfigure(encoding="utf-8", errors="replace")
        sys.stderr.reconfigure(encoding="utf-8", errors="replace")
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--exe", default=None, help="Path to kakaview.exe (default: dist/KakaView then target/release)")
    p.add_argument("--folder", default=None, help="Real mixed-format folder to open")
    p.add_argument("--rounds", type=int, default=20, help="Number of rapid-key bursts (default: 20)")
    p.add_argument("--keys-per-round", type=int, default=12, help="Keys per burst (default: 12)")
    p.add_argument("--interval-ms", type=int, default=15, help="Sleep between keys in ms (default: 15)")
    p.add_argument("--max-round-secs", type=float, default=6.0, help="Max allowed seconds per burst (default: 6.0)")
    p.add_argument("--timeout-secs", type=float, default=90.0, help="Overall / per-batch stall cap in seconds (default: 90)")
    p.add_argument("--max-commit-mb", type=float, default=3500.0, help="Max allowed PagefileUsage in MB (default: 3500)")
    args = p.parse_args()
    sys.exit(run_stress(args))


if __name__ == "__main__":
    main()
