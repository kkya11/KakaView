import ctypes
import ctypes.wintypes as wt
import json
import math
import os
import shutil
import struct
import subprocess
import sys
import time
from pathlib import Path

import numpy as np
from PIL import Image

Image.MAX_IMAGE_PIXELS = None

failures = []


def check(cond, msg):
    if not cond:
        failures.append(msg)


REPO = Path(__file__).resolve().parent.parent
EXE = Path(os.environ.get("KAKAVIEW_EXE", REPO / "target" / "release" / "kakaview.exe"))
WORK = Path(os.environ.get("TEMP", r"C:\Temp")) / "kv_e2e_stress"
if WORK.exists():
    shutil.rmtree(WORK)
WORK.mkdir(parents=True)

BIG = Path(os.environ.get("KAKAVIEW_TEST_BIG_PNG", "")) if os.environ.get("KAKAVIEW_TEST_BIG_PNG", "").strip() else None
MED = Path(os.environ.get("TEMP", r"C:\Temp")) / "kv_e2e" / "medium_2400x1800.png"
if not MED.exists():
    MED.parent.mkdir(parents=True, exist_ok=True)
    w, h = 2400, 1800
    y, x = np.mgrid[0:h, 0:w]
    arr = np.zeros((h, w, 3), dtype=np.uint8)
    arr[..., 0] = ((x // 17) * 13 + (y // 23) * 7) % 256
    arr[..., 1] = ((x * 3) ^ (y * 5)) % 256
    arr[..., 2] = ((x // 5 + y // 9) * 31) % 256
    arr[::7, :, :] = 15
    arr[:, ::11, :] = 245
    Image.fromarray(arr, "RGB").save(MED)
if BIG is None or not BIG.is_file():
    BIG = WORK / "big_synth_7200x9600.png"
    import PIL.ImageDraw
    im = Image.new("RGB", (7200, 9600), (240, 240, 240))
    d = PIL.ImageDraw.Draw(im)
    for yy in range(0, 9600, 80):
        d.line([(0, yy), (7200, yy + 40)], fill=(20, 30, 60), width=3)
        d.text((20 + (yy % 400), yy + 20), f"Big synthetic {yy} ABCD 1234", fill=(10, 10, 10))
    im.save(BIG)

ref_big = np.array(Image.open(BIG).convert("RGB"))
ref_med = np.array(Image.open(MED).convert("RGB"))


def run_batch(qa_dir, name, lines, timeout=40):
    batch = qa_dir / f"batch_{name}.txt"
    ack = qa_dir / f"batch_{name}.ack"
    for p in (batch, ack):
        if p.exists():
            p.unlink()
    tmp = qa_dir / f"batch_{name}.tmp"
    tmp.write_text("\n".join(lines) + "\n", encoding="utf-8")
    os.replace(tmp, batch)
    t0 = time.time()
    while time.time() - t0 < timeout:
        if ack.exists():
            data = json.loads(ack.read_text(encoding="utf-8"))
            if data.get("err"):
                failures.append(f"batch {name} ack err: {data['err']}")
            return data, (time.time() - t0) * 1000
        time.sleep(0.02)
    raise TimeoutError(f"{name} timeout")


def read_shot(qa_dir, name):
    p = qa_dir / f"{name}.kvrgba"
    meta = json.loads((qa_dir / f"{name}.meta.json").read_text(encoding="utf-8"))["geom"]
    if meta.get("err"):
        failures.append(f"shot {name} meta err: {meta['err']}")
    raw = p.read_bytes()
    w, h = struct.unpack("<II", raw[8:16])
    arr = np.frombuffer(raw[16:], dtype=np.uint8).reshape(h, w, 4)[..., :3].copy()
    return arr, meta


def interior_bounds(shot, meta):
    sh, sw = shot.shape[:2]
    tpx, tpy, sphys = meta["tpx"], meta["tpy"], meta["sphys"]
    lw, lh = meta["lw"], meta["lh"]
    ppp = meta["ppp"]
    if not all(math.isfinite(value) for value in (tpx, tpy, sphys, lw, lh, ppp)):
        return None, "non-finite canvas geometry"
    if sphys <= 0:
        return None, f"sphys={sphys:.6f} is not positive"
    if ppp <= 0 or lw <= 0 or lh <= 0 or sw <= 0 or sh <= 0:
        return None, f"invalid geometry ppp={ppp}, source={lw}x{lh}, shot={sw}x{sh}"
    x0 = max(16, int(math.ceil(tpx + 25 * sphys)))
    x1 = min(sw - 16, int(math.floor(tpx + (lw - 25) * sphys)))
    y0 = max(16, int(math.ceil(tpy + 25 * sphys)))
    y1 = min(sh - 16, int(math.floor(tpy + (lh - 25) * sphys)))
    if x0 >= x1 or y0 >= y1:
        return None, f"empty comparison region x={x0}:{x1} y={y0}:{y1}"
    return (x0, x1, y0, y1), None


def compare_interior(shot, meta, ref):
    bounds, error = interior_bounds(shot, meta)
    if error:
        raise ValueError(error)
    x0, x1, y0, y1 = bounds
    tpx, tpy, sphys = meta["tpx"], meta["tpy"], meta["sphys"]
    lw, lh = meta["lw"], meta["lh"]
    yy, xx = np.mgrid[y0:y1, x0:x1]
    u = np.clip(np.floor((xx + 0.5 - tpx) / sphys).astype(np.int64), 0, lw - 1)
    v = np.clip(np.floor((yy + 0.5 - tpy) / sphys).astype(np.int64), 0, lh - 1)
    expected = ref[v, u]
    actual = shot[y0:y1, x0:x1]
    exact = np.all(actual == expected, axis=-1)
    mad = np.abs(actual.astype(np.float32) - expected.astype(np.float32)).mean()
    return float(exact.mean() * 100.0), float(mad)


class PROCESS_MEMORY_COUNTERS(ctypes.Structure):
    _fields_ = [
        ("cb", wt.DWORD), ("PageFaultCount", wt.DWORD),
        ("PeakWorkingSetSize", ctypes.c_size_t), ("WorkingSetSize", ctypes.c_size_t),
        ("QuotaPeakPagedPoolUsage", ctypes.c_size_t), ("QuotaPagedPoolUsage", ctypes.c_size_t),
        ("QuotaPeakNonPagedPoolUsage", ctypes.c_size_t), ("QuotaNonPagedPoolUsage", ctypes.c_size_t),
        ("PagefileUsage", ctypes.c_size_t), ("PeakPagefileUsage", ctypes.c_size_t),
    ]


def mem_mb(pid):
    k32 = ctypes.WinDLL("kernel32.dll")
    psapi = ctypes.WinDLL("psapi.dll")
    k32.OpenProcess.restype = wt.HANDLE
    k32.OpenProcess.argtypes = [wt.DWORD, wt.BOOL, wt.DWORD]
    h = k32.OpenProcess(0x0400 | 0x0010, False, pid)
    if not h:
        return 0.0
    pmc = PROCESS_MEMORY_COUNTERS()
    pmc.cb = ctypes.sizeof(pmc)
    psapi.GetProcessMemoryInfo(h, ctypes.byref(pmc), pmc.cb)
    k32.CloseHandle(h)
    return pmc.WorkingSetSize / (1024 * 1024)


def bitblt_screen(hwnd):
    user32 = ctypes.WinDLL("user32.dll")
    gdi32 = ctypes.WinDLL("gdi32.dll")
    user32.SetProcessDPIAware()
    r = wt.RECT()
    user32.GetClientRect(hwnd, ctypes.byref(r))
    w, h = r.right - r.left, r.bottom - r.top
    pt = wt.POINT(0, 0)
    user32.ClientToScreen(hwnd, ctypes.byref(pt))

    SRCCOPY = 0x00CC0020
    CAPTUREBLT = 0x40000000
    hdc_screen = user32.GetDC(None)
    hdc_mem = gdi32.CreateCompatibleDC(hdc_screen)
    hbmp = gdi32.CreateCompatibleBitmap(hdc_screen, w, h)
    gdi32.SelectObject(hdc_mem, hbmp)
    gdi32.BitBlt(hdc_mem, 0, 0, w, h, hdc_screen, pt.x, pt.y, SRCCOPY | CAPTUREBLT)

    class BITMAPINFOHEADER(ctypes.Structure):
        _fields_ = [("biSize", wt.DWORD), ("biWidth", wt.LONG), ("biHeight", wt.LONG),
                    ("biPlanes", wt.WORD), ("biBitCount", wt.WORD), ("biCompression", wt.DWORD),
                    ("biSizeImage", wt.DWORD), ("biXPelsPerMeter", wt.LONG), ("biYPelsPerMeter", wt.LONG),
                    ("biClrUsed", wt.DWORD), ("biClrImportant", wt.DWORD)]

    class BITMAPINFO(ctypes.Structure):
        _fields_ = [("bmiHeader", BITMAPINFOHEADER), ("bmiColors", wt.DWORD * 3)]

    bmi = BITMAPINFO()
    bmi.bmiHeader.biSize = ctypes.sizeof(BITMAPINFOHEADER)
    bmi.bmiHeader.biWidth = w
    bmi.bmiHeader.biHeight = -h
    bmi.bmiHeader.biPlanes = 1
    bmi.bmiHeader.biBitCount = 32
    bmi.bmiHeader.biCompression = 0
    buf = (ctypes.c_ubyte * (w * h * 4))()
    gdi32.GetDIBits(hdc_mem, hbmp, 0, h, buf, ctypes.byref(bmi), 0)
    gdi32.DeleteObject(hbmp)
    gdi32.DeleteDC(hdc_mem)
    user32.ReleaseDC(None, hdc_screen)
    arr = np.frombuffer(buf, dtype=np.uint8).reshape(h, w, 4)
    return arr[..., [2, 1, 0]].copy()


def find_hwnd_for_pid(pid):
    user32 = ctypes.WinDLL("user32.dll")
    found = []
    EnumWindowsProc = ctypes.WINFUNCTYPE(ctypes.c_bool, wt.HWND, wt.LPARAM)
    def cb(hwnd, lparam):
        p = wt.DWORD()
        user32.GetWindowThreadProcessId(hwnd, ctypes.byref(p))
        if p.value == pid and user32.IsWindowVisible(hwnd):
            found.append(hwnd)
        return True
    user32.EnumWindows(EnumWindowsProc(cb), 0)
    return found[0] if found else None


print("=== STRESS TEST: BIG 93MP PNG ===", flush=True)
qa = WORK / "qa_big"
cfg = WORK / "cfg_big"
qa.mkdir(); cfg.mkdir()
env = dict(os.environ, KAKAVIEW_QA_DIR=str(qa), KAKAVIEW_CONFIG_DIR=str(cfg), KAKAVIEW_ISOLATED="1")
t0 = time.time()
proc = subprocess.Popen([str(EXE), "--isolated", str(BIG)], env=env, cwd=str(WORK))
try:
    # Set clean bg as soon as possible
    run_batch(qa, "init", ["clean 1", "white_bg"], timeout=10)

    # A. Rapid double-click IMMEDIATELY while pixel_store is still filling (first 1-2 seconds)
    # Pick an off-center point (logical coords inside 1280x800 window)
    px, py = 760.0, 260.0
    run_batch(qa, "fast_dbl", [f"dblclick {px} {py}", "wait_idle 4000", "sleep 100", "shot fast_dbl"], timeout=15)
    s, m = read_shot(qa, "fast_dbl")
    print(f"A. Initial frame: t_ms={m['t_ms']} sphys={m['sphys']} tiles={m['tiles']} focused={m['win_focused']} err={m['err']!r}", flush=True)
    _, geometry_error = interior_bounds(s, m)
    if geometry_error:
        name = "fast_dbl_geometry_retry"
        print(f"A. Frame at {m['t_ms']}ms cannot be compared ({geometry_error}), waiting to recapture", flush=True)
        _, ms = run_batch(qa, name, ["sleep 1500", f"shot {name}"], timeout=6)
        s, m = read_shot(qa, name)
        _, geometry_error = interior_bounds(s, m)
        print(f"A. {name}: waited {ms:.0f}ms, t_ms={m['t_ms']} sphys={m['sphys']} err={m['err']!r}", flush=True)
        if geometry_error:
            raise RuntimeError(f"A. No comparable frame after bounded recapture: {geometry_error}")

    ex, mad = compare_interior(s, m, ref_big)
    if ex < 99.9 and (m.get("store_failed") or m.get("store_rows", 0) < m.get("store_h", 1)):
        print("A. store not ready or failed on first comparable frame, waiting idle and re-checking...", flush=True)
        _, ms = run_batch(qa, "fast_dbl_retry", ["wait_idle 6000", "sleep 300", "shot fast_dbl_retry"], timeout=20)
        s, m = read_shot(qa, "fast_dbl_retry")
        print(f"A. fast_dbl_retry: waited {ms:.0f}ms, t_ms={m['t_ms']} sphys={m['sphys']} err={m['err']!r}", flush=True)
        ex, mad = compare_interior(s, m, ref_big)
    ua = (px * m["ppp"] + 0.5 - m["tpx"]) / m["sphys"]
    va = (py * m["ppp"] + 0.5 - m["tpy"]) / m["sphys"]
    print(f"A. Fast dblclick during open: exact={ex:.3f}% mad={mad:.4f} src_at_click=({ua:.1f},{va:.1f}) store={m['store_rows']}/{m['store_h']} store_failed={m.get('store_failed')} zoom={m['zoom']:.4f} mem={mem_mb(proc.pid):.0f}MB", flush=True)
    check(ex >= 99.9, f"A fast_dbl exact={ex:.3f}% < 99.9%")
    check(abs(m["sphys"] - 1.0) < 1e-3, f"A fast_dbl sphys={m['sphys']:.6f} != 1.0 (not at 1:1 physical ratio)")

    # B. Flick pan series WITHOUT wait_idle: measure 200ms after drag release
    for i, cmd in enumerate([
        "drag 700 450 350 220 5",
        "drag 350 220 1000 580 5",
        "drag 1000 580 600 300 5",
        "drag 600 300 900 480 4",
    ], 1):
        _, ms = run_batch(qa, f"flick{i}", [cmd, "sleep 200", f"shot flick{i}"], timeout=15)
        s, m = read_shot(qa, f"flick{i}")
        ex, mad = compare_interior(s, m, ref_big)
        print(f"B. Flick {i} (+200ms after release): exact={ex:.3f}% mad={mad:.4f} ox={m['ox']:.1f} oy={m['oy']:.1f} pending={m['pending']} mem={mem_mb(proc.pid):.0f}MB", flush=True)
        check(ex >= 99.9, f"B flick {i} exact={ex:.3f}% < 99.9%")

    # C. Repeat anchor precision test from fit mode
    run_batch(qa, "tofit", ["key 0", "sleep 250", "shot pre_c"])
    _, mc = read_shot(qa, "pre_c")
    ox0, oy0, zoom0 = mc["ox"], mc["oy"], mc["zoom"]
    ub = (px - (mc["cx"] - ox0 + ox0)) / zoom0 + mc["lw"] * 0.5
    # compute using origin+center formula directly:
    origin_x = mc["cx"] - ox0
    origin_y = mc["cy"] - oy0
    ub = (px - (origin_x + ox0)) / zoom0 + mc["lw"] * 0.5
    vb = (py - (origin_y + oy0)) / zoom0 + mc["lh"] * 0.5
    run_batch(qa, "anchor_c", [f"dblclick {px} {py}", "wait_idle 3000", "sleep 100", "shot after_c"])
    sc, mc2 = read_shot(qa, "after_c")
    # find which source pixel's texel covers screen point (px*ppp, py*ppp):
    ppp = mc2["ppp"]
    u_hit = math.floor((px * ppp - mc2["tpx"]) / mc2["sphys"])
    v_hit = math.floor((py * ppp - mc2["tpy"]) / mc2["sphys"])
    center_screen_x = mc2["tpx"] + (ub + 0.5 - 0.5) * mc2["sphys"]  # center of source pixel floor(ub)
    ub_cx = mc2["tpx"] + (math.floor(ub) + 0.5) * mc2["sphys"]
    vb_cy = mc2["tpy"] + (math.floor(vb) + 0.5) * mc2["sphys"]
    delta_x = ub_cx - px * ppp
    delta_y = vb_cy - py * ppp
    ex_c, mad_c = compare_interior(sc, mc2, ref_big)
    print(f"C. Precise anchor from fit: exact={ex_c:.3f}% clicked_src=({ub:.2f},{vb:.2f}) source_center_at_after=({ub_cx:.2f},{vb_cy:.2f}) vs click_phys=({px*ppp:.2f},{py*ppp:.2f}) delta_px=({delta_x:.3f},{delta_y:.3f})", flush=True)
    check(ex_c >= 99.9, f"C anchor exact={ex_c:.3f}% < 99.9%")
    check(
        max(abs(delta_x), abs(delta_y)) <= 1.0,
        f"C anchor error delta=({delta_x:.3f},{delta_y:.3f}) px exceeds 1.0 px",
    )

    # D. Real desktop BitBlt screenshot comparison (screen pixel vs GPU screenshot pixel vs source)
    hwnd = find_hwnd_for_pid(proc.pid)
    if hwnd:
        import subprocess as sp
        ps = sp.run(["powershell", "-NoProfile", "-Command", f"(Add-Type -Namespace W -Name U -MemberDefinition '[System.Runtime.InteropServices.DllImport(\"user32.dll\")] public static extern bool SetForegroundWindow(System.IntPtr h); [System.Runtime.InteropServices.DllImport(\"user32.dll\")] public static extern bool ShowWindow(System.IntPtr h, int n);' -PassThru)::ShowWindow({hwnd}, 9); (Add-Type -Namespace W2 -Name U2 -MemberDefinition '[System.Runtime.InteropServices.DllImport(\"user32.dll\")] public static extern bool SetForegroundWindow(System.IntPtr h);' -PassThru)::SetForegroundWindow({hwnd})"], capture_output=True, text=True)
        time.sleep(0.5)
        run_batch(qa, "screen_ready", ["sleep 300", "shot gpu_for_bb"])
        gpu, mg = read_shot(qa, "gpu_for_bb")
        bb = bitblt_screen(hwnd)
        # Find offset between gpu image and bb (client rect vs bitblt origin) using template matching on a patch
        # Actually bitblt_screen starts at client (0,0) via ClientToScreen, so sizes should match:
        if bb.shape == gpu.shape:
            diff = np.abs(bb.astype(np.int16) - gpu.astype(np.int16)).max(axis=-1)
            frac_diff = float((diff > 4).mean() * 100)
            print(f"D. Desktop BitBlt vs GPU buffer: shape={bb.shape} pixels differing (>4) = {frac_diff:.2f}%", flush=True)
            # Compare BitBlt directly to ref_big on interior
            ex_bb, mad_bb = compare_interior(bb, mg, ref_big)
            print(f"D. Desktop BitBlt vs original source: exact={ex_bb:.3f}% mad={mad_bb:.4f}", flush=True)
            check(ex_bb >= 99.9, f"D BitBlt vs source exact={ex_bb:.3f}% < 99.9%")
        else:
            print(f"D. BitBlt shape {bb.shape} != GPU shape {gpu.shape}", flush=True)
            failures.append(f"D BitBlt shape {bb.shape} != GPU shape {gpu.shape}")
    else:
        print("D. HWND not found for BitBlt test", flush=True)
        failures.append("D HWND not found for BitBlt test")

    # Peak memory measure after moving to multiple far-apart regions (memory retention check)
    for k, cmd in enumerate([
        "drag 600 300 1500 900 5",
        "drag 1500 900 200 100 5",
        "drag 200 100 1200 1000 5",
    ], 1):
        run_batch(qa, f"far{k}", [cmd, "wait_idle 1500", "sleep 200"])
    print(f"Memory after visiting 7 far regions on 93MP image: {mem_mb(proc.pid):.1f} MB", flush=True)
    run_batch(qa, "quit", ["quit"], timeout=5)
finally:
    if proc.poll() is None:
        proc.kill()
        proc.wait()
print("STRESS DONE", flush=True)
if failures:
    print(f"FAILED CHECKS ({len(failures)}):", flush=True)
    for f in failures:
        print(f"  - {f}", flush=True)
    sys.exit(1)
print("STRESS ALL CHECKS PASSED", flush=True)
sys.exit(0)
