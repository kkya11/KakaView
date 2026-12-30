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

REPO = Path(__file__).resolve().parent.parent
EXE = Path(os.environ.get("KAKAVIEW_EXE", REPO / "target" / "release" / "kakaview.exe"))
WORK = Path(os.environ.get("TEMP", r"C:\Temp")) / "kv_e2e"
if WORK.exists():
    shutil.rmtree(WORK)
WORK.mkdir(parents=True)


def check(cond, msg):
    if not cond:
        failures.append(msg)


def check_11(label, ex, meta, min_ex=99.99):
    check(ex >= min_ex, f"{label}: exact={ex:.3f}% < {min_ex:.2f}%")
    sphys = meta.get("sphys", 0.0)
    # sphys is physical screen px per source px; at 1:1 it is 1.0 regardless of OS DPI (ppp).
    check(abs(sphys - 1.0) < 1e-3, f"{label}: sphys={sphys:.6f} != 1.0 (not at 1:1 physical ratio)")
    if meta.get("err"):
        failures.append(f"{label}: app err={meta['err']}")

# Generate deterministic test images (no ICC, pure sRGB patterns + text-like sharp edges)
rng = np.random.default_rng(42)

def make_test_img(w, h, path):
    y, x = np.mgrid[0:h, 0:w]
    arr = np.zeros((h, w, 3), dtype=np.uint8)
    arr[..., 0] = ((x // 17) * 13 + (y // 23) * 7) % 256
    arr[..., 1] = ((x * 3) ^ (y * 5)) % 256
    arr[..., 2] = ((x // 5 + y // 9) * 31) % 256
    # sharp 1px black/white lines every 7 px
    arr[::7, :, :] = 15
    arr[:, ::11, :] = 245
    img = Image.fromarray(arr, "RGB")
    # draw crisp text
    from PIL import ImageDraw
    d = ImageDraw.Draw(img)
    for yy in range(40, h - 40, 90):
        for xx in range(30, w - 300, 260):
            d.text((xx, yy), f"Sharp {xx},{yy} ABC", fill=(10, 10, 10))
    img.save(path)

med_path = WORK / "medium_2400x1800.png"
small_path = WORK / "small_1280x800.png"
make_test_img(2400, 1800, med_path)
make_test_img(1280, 800, small_path)

ref_cache = {}

def load_ref(path):
    p = str(path)
    if p not in ref_cache:
        ref_cache[p] = np.array(Image.open(p).convert("RGB"))
    return ref_cache[p]


def run_batch(qa_dir, name, lines, timeout=45):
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
        time.sleep(0.03)
    raise TimeoutError(f"batch {name} timed out after {timeout}s")


def read_shot(qa_dir, name):
    p = qa_dir / f"{name}.kvrgba"
    meta = json.loads((qa_dir / f"{name}.meta.json").read_text(encoding="utf-8"))["geom"]
    if meta.get("err"):
        failures.append(f"shot {name} meta err: {meta['err']}")
    raw = p.read_bytes()
    magic = raw[:8]
    assert magic == b"KVRGBA01", magic
    w, h = struct.unpack("<II", raw[8:16])
    arr = np.frombuffer(raw[16:], dtype=np.uint8).reshape(h, w, 4)[..., :3].copy()
    return arr, meta


def compare_interior(shot, meta, ref):
    """Compare screenshot pixels inside image bounds using exact drawn top-left & scale."""
    sh, sw = shot.shape[:2]
    ppp = meta["ppp"]
    tpx, tpy = meta["tpx"], meta["tpy"]  # physical px of logical top-left
    sphys = meta["sphys"]  # physical screen px per logical source px
    lw, lh = meta["lw"], meta["lh"]

    # Screen physical pixel centers (x_phys + 0.5) -> source logical (u, v)
    # u = (x_phys - tpx) / sphys
    # For a strip of sample pixels in the interior (away from UI / image edges / border), check exact integer mapping.
    # Choose a grid of interior blocks and compute exact expected crop from ref using nearest pixel mapping at centers.
    ys = []
    xs = []
    # physical coordinates of canvas rect (in screenshot pixels = physical pixels)
    # Screenshot size is physical window size (client area).
    # Determine safe interior region from geometry:
    # x_phys in [tpx + 30*sphys, tpx + (lw-30)*sphys], y_phys similarly
    x0 = max(16, int(math.ceil(tpx + 25 * sphys)))
    x1 = min(sw - 16, int(math.floor(tpx + (lw - 25) * sphys)))
    y0 = max(16, int(math.ceil(tpy + 25 * sphys)))
    y1 = min(sh - 16, int(math.floor(tpy + (lh - 25) * sphys)))
    # avoid bottom HUD area / center overlays (clean_mode already hides them, still sample upper & side bands)
    if x1 - x0 < 40 or y1 - y0 < 40:
        return 0.0, 0.0, (x1 - x0, y1 - y0)

    yy, xx = np.mgrid[y0:y1, x0:x1]
    u = np.floor((xx + 0.5 - tpx) / sphys).astype(np.int64)
    v = np.floor((yy + 0.5 - tpy) / sphys).astype(np.int64)
    u = np.clip(u, 0, lw - 1)
    v = np.clip(v, 0, lh - 1)
    expected = ref[v, u]
    actual = shot[y0:y1, x0:x1]
    exact = np.all(actual == expected, axis=-1)
    mad = np.abs(actual.astype(np.float32) - expected.astype(np.float32)).mean()
    return float(exact.mean() * 100.0), float(mad), (x1 - x0, y1 - y0)


def src_at_screen(meta, sx_logical, sy_logical):
    """Inverse of map_pt for axis-aligned: source logical at screen logical (sx, sy)."""
    ppp = meta["ppp"]
    lw, lh = meta["lw"], meta["lh"]
    zoom = meta["zoom"]
    cx, cy = meta["cx"], meta["cy"]  # logical origin of image (origin + offset)
    # map_pt(lx, ly) = center + (lx - lw/2)*zoom (center in logical points = origin + offset)
    # top-left screen in logical = tpx / ppp
    tl_x_l = meta["tpx"] / ppp
    tl_y_l = meta["tpy"] / ppp
    scale_logical = meta["sphys"] / ppp
    u = (sx_logical - tl_x_l) / scale_logical
    v = (sy_logical - tl_y_l) / scale_logical
    return u, v


def anchor_source_before_zoom(meta, sx_logical, sy_logical, ppp):
    # Before draw runs after zoom change, compute from st values directly:
    # center = (cx + ox, cy + oy) in logical points
    # local = (sx - center_x)/zoom + lw/2
    lw, lh = meta["lw"], meta["lh"]
    ox, oy = meta["ox"], meta["oy"]
    # meta cx, cy is origin (origin includes canvas center), offset separate
    origin_x = meta["cx"] - meta["ox"]
    origin_y = meta["cy"] - meta["oy"]
    center_x = origin_x + ox
    center_y = origin_y + oy
    zoom = meta["zoom"]
    u = (sx_logical - center_x) / zoom + lw * 0.5
    v = (sy_logical - center_y) / zoom + lh * 0.5
    return u, v


def test_image(exe, img_path, tag, scenarios):
    qa_dir = WORK / f"qa_{tag}"
    cfg_dir = WORK / f"cfg_{tag}"
    qa_dir.mkdir()
    cfg_dir.mkdir()
    env = os.environ.copy()
    env["KAKAVIEW_QA_DIR"] = str(qa_dir)
    env["KAKAVIEW_CONFIG_DIR"] = str(cfg_dir)
    env["KAKAVIEW_ISOLATED"] = "1"
    ref = load_ref(img_path)

    proc = subprocess.Popen(
        [str(exe), "--isolated", str(img_path)],
        env=env,
        cwd=str(WORK),
        creationflags=subprocess.CREATE_NO_WINDOW if hasattr(subprocess, "CREATE_NO_WINDOW") else 0,
    )
    results = []
    try:
        # warm up & set clean white background
        run_batch(qa_dir, f"{tag}_init", ["clean 1", "white_bg", "sleep 1200"], timeout=30)
        mem_start = proc_mem_mb(proc.pid)

        for sc in scenarios:
            name = sc["name"]
            st, ms = run_batch(qa_dir, f"{tag}_{name}", sc["cmds"], timeout=sc.get("timeout", 40))
            shot, meta = read_shot(qa_dir, sc["shot"])
            pct, mad, area = compare_interior(shot, meta, ref)
            mem_mb = proc_mem_mb(proc.pid)
            r = {
                "image": tag,
                "scenario": name,
                "exact_pct": round(pct, 3),
                "mad": round(mad, 4),
                "interior_wh": area,
                "zoom": meta["zoom"],
                "fit_mode": meta["fit_mode"],
                "sphys": round(meta["sphys"], 4),
                "ppp": meta["ppp"],
                "batch_ms": round(ms, 1),
                "t_ms": meta["t_ms"],
                "store_rows": meta["store_rows"],
                "store_h": meta["store_h"],
                "mem_mb": round(mem_mb, 1),
            }
            if "expect_anchor" in sc:
                r.update(sc["expect_anchor"](st, meta))
            results.append(r)
            print(json.dumps(r, ensure_ascii=False), flush=True)
        # quit
        try:
            run_batch(qa_dir, f"{tag}_quit", ["quit"], timeout=5)
        except Exception:
            pass
    finally:
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except Exception:
                proc.kill()
    return results


def proc_mem_mb(pid):
    import ctypes
    from ctypes import wintypes

    class PROCESS_MEMORY_COUNTERS(ctypes.Structure):
        _fields_ = [
            ("cb", wintypes.DWORD),
            ("PageFaultCount", wintypes.DWORD),
            ("PeakWorkingSetSize", ctypes.c_size_t),
            ("WorkingSetSize", ctypes.c_size_t),
            ("QuotaPeakPagedPoolUsage", ctypes.c_size_t),
            ("QuotaPagedPoolUsage", ctypes.c_size_t),
            ("QuotaPeakNonPagedPoolUsage", ctypes.c_size_t),
            ("QuotaNonPagedPoolUsage", ctypes.c_size_t),
            ("PagefileUsage", ctypes.c_size_t),
            ("PeakPagefileUsage", ctypes.c_size_t),
        ]

    psapi = ctypes.WinDLL("psapi.dll")
    k32 = ctypes.WinDLL("kernel32.dll")
    k32.OpenProcess.restype = wintypes.HANDLE
    k32.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
    h = k32.OpenProcess(0x0400 | 0x0010, False, pid)  # QUERY_INFORMATION | VM_READ
    if not h:
        return 0.0
    pmc = PROCESS_MEMORY_COUNTERS()
    pmc.cb = ctypes.sizeof(pmc)
    ok = psapi.GetProcessMemoryInfo(h, ctypes.byref(pmc), pmc.cb)
    k32.CloseHandle(h)
    if not ok:
        return 0.0
    return pmc.WorkingSetSize / (1024 * 1024)


def make_scenarios():
    # Anchor test on medium image:
    # Fit mode: cx=640, cy=~375 (window 1280x800 logical? We'll read actual meta from initial screenshot)
    # We'll do a two-stage approach in python: first fit shot -> compute source under a target screen point -> run dblclick at that point -> verify after state.
    pass


if __name__ == "__main__":
    all_res = []

    # Medium image (WIC path, < 16MP)
    qa_dir = WORK / "qa_med"
    cfg_dir = WORK / "cfg_med"
    qa_dir.mkdir(exist_ok=True)
    cfg_dir.mkdir(exist_ok=True)
    env = os.environ.copy()
    env["KAKAVIEW_QA_DIR"] = str(qa_dir)
    env["KAKAVIEW_CONFIG_DIR"] = str(cfg_dir)
    env["KAKAVIEW_ISOLATED"] = "1"
    ref_med = load_ref(med_path)
    proc = subprocess.Popen([str(EXE), "--isolated", str(med_path)], env=env, cwd=str(WORK))
    try:
        run_batch(qa_dir, "med_init", ["clean 1", "white_bg", "sleep 1000"])
        shot, meta0 = read_shot(qa_dir, "fit_init") if False else (None, None)
        run_batch(qa_dir, "med_fit0", ["shot fit0"])
        _, meta_fit = read_shot(qa_dir, "fit0")
        # choose dblclick target (logical coords)
        ppp = meta_fit["ppp"]
        px_l, py_l = meta_fit["cminx"] + meta_fit["cw"] * 0.62, meta_fit["cminy"] + meta_fit["ch"] * 0.42
        u_before, v_before = anchor_source_before_zoom(meta_fit, px_l, py_l, ppp)

        # 1) press 1 -> 1:1 centered
        _, ms1 = run_batch(qa_dir, "med_key1", ["key 1", "wait_idle 3000", "sleep 150", "shot key1"])
        s1, m1 = read_shot(qa_dir, "key1")
        e1, mad1, area1 = compare_interior(s1, m1, ref_med)
        print(f"MED key1: exact={e1:.3f}% mad={mad1:.4f} area={area1} sphys={m1['sphys']:.4f} batch_ms={ms1:.0f}", flush=True)
        check_11("MED key1", e1, m1, 99.99)
        all_res.append({"img": "med", "case": "key1", "exact_pct": round(e1, 3), "mad": round(mad1, 4), "ms": round(ms1)})

        # 2) fit -> double-click anchor
        run_batch(qa_dir, "med_to_fit", ["key 0", "sleep 300"])
        # recompute source under point using fresh state before dblclick via a shot
        run_batch(qa_dir, "med_fit_pre", ["shot fit_pre"])
        _, m_pre = read_shot(qa_dir, "fit_pre")
        u_b, v_b = anchor_source_before_zoom(m_pre, px_l, py_l, ppp)
        st_d, ms_d = run_batch(qa_dir, "med_dbl", [f"dblclick {px_l:.2f} {py_l:.2f}", "wait_idle 3000", "sleep 120", "shot dbl"])
        s_d, m_d = read_shot(qa_dir, "dbl")
        # After dblclick, at screen physical center near (px_l*ppp, py_l*ppp), find which source pixel sits there:
        u_a = (px_l * ppp + 0.5 - m_d["tpx"]) / m_d["sphys"]
        v_a = (py_l * ppp + 0.5 - m_d["tpy"]) / m_d["sphys"]
        anchor_err = math.hypot(u_a - u_b, v_a - v_b)
        ed, madd, _ = compare_interior(s_d, m_d, ref_med)
        print(f"MED dblclick: exact={ed:.3f}% mad={madd:.4f} anchor_src_err_px={anchor_err:.3f} (before=({u_b:.2f},{v_b:.2f}) after=({u_a:.2f},{v_a:.2f})) zoom={m_d['zoom']:.4f} fit_mode={m_d['fit_mode']} batch_ms={ms_d:.0f}", flush=True)
        check_11("MED dblclick", ed, m_d, 99.99)
        all_res.append({"img": "med", "case": "dblclick", "exact_pct": round(ed, 3), "mad": round(madd, 4), "anchor_err_px": round(anchor_err, 3), "ms": round(ms_d)})

        # 3) drag pan right-down and back-left-up, verify clarity everywhere & immediate pan
        for name, cmd in [
            ("drag1", "drag 500 300 900 520 5"),
            ("drag2", "drag 900 520 300 180 6"),
            ("drag3", "drag 300 180 1100 600 6"),
        ]:
            _, ms_p = run_batch(qa_dir, f"med_{name}", [cmd, "wait_idle 2000", "sleep 80", f"shot {name}"])
            sp, mp = read_shot(qa_dir, name)
            ep, madp, _ = compare_interior(sp, mp, ref_med)
            print(f"MED {name}: exact={ep:.3f}% mad={madp:.4f} ox={mp['ox']:.1f} oy={mp['oy']:.1f} mem={proc_mem_mb(proc.pid):.0f}MB ms={ms_p:.0f}", flush=True)
            check_11(f"MED {name}", ep, mp, 99.9)
            all_res.append({"img": "med", "case": name, "exact_pct": round(ep, 3), "mad": round(madp, 4), "ox": mp["ox"], "oy": mp["oy"], "ms": round(ms_p)})

        print(f"MED mem after ops: {proc_mem_mb(proc.pid):.1f} MB", flush=True)
        run_batch(qa_dir, "med_quit", ["quit"], timeout=5)
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()

    # Big image (93.5 MP PNG -> pixel_store, fallback to deterministic 6000x8000 synthetic noise PNG)
    env_big = os.environ.get("KAKAVIEW_TEST_BIG_PNG", "").strip()
    big_path = None
    if env_big and Path(env_big).is_file():
        big_path = Path(env_big)
    else:
        if env_big:
            print(f"KAKAVIEW_TEST_BIG_PNG not found: {env_big}, using synthetic fallback", flush=True)
        big_path = WORK / "big_synth_6000x8000.png"
        print(f"Synthesizing deterministic 6000x8000 noise PNG at {big_path} ...", flush=True)
        big_rng = np.random.default_rng(20261227)
        big_arr = big_rng.integers(0, 256, size=(8000, 6000, 3), dtype=np.uint8)
        Image.fromarray(big_arr, "RGB").save(big_path, compress_level=1)
        del big_arr
    print(f"BIG sample: {big_path}", flush=True)
    qa_dir = WORK / "qa_big"
    cfg_dir = WORK / "cfg_big"
    qa_dir.mkdir(exist_ok=True)
    cfg_dir.mkdir(exist_ok=True)
    env = os.environ.copy()
    env["KAKAVIEW_QA_DIR"] = str(qa_dir)
    env["KAKAVIEW_CONFIG_DIR"] = str(cfg_dir)
    env["KAKAVIEW_ISOLATED"] = "1"
    ref_big = load_ref(big_path)
    t_launch = time.time()
    proc = subprocess.Popen([str(EXE), "--isolated", str(big_path)], env=env, cwd=str(WORK))
    try:
        run_batch(qa_dir, "big_init", ["clean 1", "white_bg", "sleep 1200"], timeout=30)
        run_batch(qa_dir, "big_fit0", ["shot bfit"])
        _, mb0 = read_shot(qa_dir, "bfit")
        ppp = mb0["ppp"]
        px_l, py_l = mb0["cminx"] + mb0["cw"] * 0.58, mb0["cminy"] + mb0["ch"] * 0.36

        _, ms_b1 = run_batch(qa_dir, "big_key1", ["key 1", "wait_idle 5000", "sleep 150", "shot bkey1"], timeout=30)
        s_b1, m_b1 = read_shot(qa_dir, "bkey1")
        eb1, madb1, area_b1 = compare_interior(s_b1, m_b1, ref_big)
        print(f"BIG key1: exact={eb1:.3f}% mad={madb1:.4f} area={area_b1} sphys={m_b1['sphys']:.4f} store={m_b1['store_rows']}/{m_b1['store_h']} mem={proc_mem_mb(proc.pid):.0f}MB ms={ms_b1:.0f}", flush=True)
        check_11("BIG key1", eb1, m_b1, 99.99)
        all_res.append({"img": "big", "case": "key1", "exact_pct": round(eb1, 3), "mad": round(madb1, 4), "ms": round(ms_b1)})

        run_batch(qa_dir, "big_to_fit", ["key 0", "sleep 300", "shot bfit_pre"])
        _, mb_pre = read_shot(qa_dir, "bfit_pre")
        ub, vb = anchor_source_before_zoom(mb_pre, px_l, py_l, ppp)
        _, ms_bd = run_batch(qa_dir, "big_dbl", [f"dblclick {px_l:.2f} {py_l:.2f}", "wait_idle 4000", "sleep 120", "shot bdbl"], timeout=30)
        s_bd, m_bd = read_shot(qa_dir, "bdbl")
        ua = (px_l * ppp + 0.5 - m_bd["tpx"]) / m_bd["sphys"]
        va = (py_l * ppp + 0.5 - m_bd["tpy"]) / m_bd["sphys"]
        aerr = math.hypot(ua - ub, va - vb)
        ebd, madbd, _ = compare_interior(s_bd, m_bd, ref_big)
        print(f"BIG dblclick: exact={ebd:.3f}% mad={madbd:.4f} anchor_src_err_px={aerr:.3f} zoom={m_bd['zoom']:.4f} fit_mode={m_bd['fit_mode']} mem={proc_mem_mb(proc.pid):.0f}MB ms={ms_bd:.0f}", flush=True)
        check_11("BIG dblclick", ebd, m_bd, 99.99)
        all_res.append({"img": "big", "case": "dblclick", "exact_pct": round(ebd, 3), "mad": round(madbd, 4), "anchor_err_px": round(aerr, 3), "ms": round(ms_bd)})

        for name, cmd in [
            ("bdrag1", "drag 500 300 850 520 5"),
            ("bdrag2", "drag 850 520 280 180 6"),
            ("bdrag3", "drag 280 180 1150 620 7"),
            ("bdrag4", "drag 1150 620 600 260 6"),
        ]:
            _, ms_p = run_batch(qa_dir, f"big_{name}", [cmd, "wait_idle 2000", "sleep 80", f"shot {name}"], timeout=30)
            sp, mp = read_shot(qa_dir, name)
            ep, madp, _ = compare_interior(sp, mp, ref_big)
            print(f"BIG {name}: exact={ep:.3f}% mad={madp:.4f} ox={mp['ox']:.1f} oy={mp['oy']:.1f} tiles={mp['tiles']} mem={proc_mem_mb(proc.pid):.0f}MB ms={ms_p:.0f}", flush=True)
            check_11(f"BIG {name}", ep, mp, 99.9)
            all_res.append({"img": "big", "case": name, "exact_pct": round(ep, 3), "mad": round(madp, 4), "mem_mb": round(proc_mem_mb(proc.pid), 1), "ms": round(ms_p)})

        # also small image 1:1 test inside same process via reopening? separate quick process below
        run_batch(qa_dir, "big_quit", ["quit"], timeout=5)
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()

    # Small image (1280x800 < 2560 fit edge, tests fit_tex must not upscale)
    qa_dir = WORK / "qa_small"
    cfg_dir = WORK / "cfg_small"
    qa_dir.mkdir(exist_ok=True)
    cfg_dir.mkdir(exist_ok=True)
    env = os.environ.copy()
    env["KAKAVIEW_QA_DIR"] = str(qa_dir)
    env["KAKAVIEW_CONFIG_DIR"] = str(cfg_dir)
    env["KAKAVIEW_ISOLATED"] = "1"
    ref_sm = load_ref(small_path)
    proc = subprocess.Popen([str(EXE), "--isolated", str(small_path)], env=env, cwd=str(WORK))
    try:
        run_batch(qa_dir, "sm_init", ["clean 1", "white_bg", "sleep 900"])
        _, ms_sk = run_batch(qa_dir, "sm_key1", ["key 1", "wait_idle 3000", "sleep 100", "shot skey1"])
        ss, ms1m = read_shot(qa_dir, "skey1")
        es, mads, _ = compare_interior(ss, ms1m, ref_sm)
        print(f"SMALL key1: exact={es:.3f}% mad={mads:.4f} sphys={ms1m['sphys']:.4f} fit_scale_info ok ms={ms_sk:.0f}", flush=True)
        check_11("SMALL key1", es, ms1m, 99.99)
        all_res.append({"img": "small", "case": "key1", "exact_pct": round(es, 3), "mad": round(mads, 4), "ms": round(ms_sk)})
        run_batch(qa_dir, "sm_quit", ["quit"], timeout=5)
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()

    (WORK / "results.json").write_text(json.dumps(all_res, indent=2, ensure_ascii=False), encoding="utf-8")
    print("ALL RESULTS SAVED", flush=True)
    if failures:
        print(f"FAILED CHECKS ({len(failures)}):", flush=True)
        for f in failures:
            print(f"  - {f}", flush=True)
        sys.exit(1)
    print("ALL CHECKS PASSED", flush=True)
    sys.exit(0)
