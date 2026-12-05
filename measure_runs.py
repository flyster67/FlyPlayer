#!/usr/bin/env python3
import argparse
from contextlib import nullcontext
import sys
import os
import time
import subprocess
import statistics
import tempfile

if sys.platform == "win32":
    import ctypes
    from ctypes import wintypes

    class PROCESS_MEMORY_COUNTERS_EX(ctypes.Structure):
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
            ("PrivateUsage", ctypes.c_size_t),
        ]

    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel32.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
    kernel32.OpenProcess.restype = wintypes.HANDLE
    kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
    kernel32.CloseHandle.restype = wintypes.BOOL
    try:
        get_process_memory_info = kernel32.K32GetProcessMemoryInfo
    except AttributeError:
        get_process_memory_info = ctypes.WinDLL("psapi", use_last_error=True).GetProcessMemoryInfo
    get_process_memory_info.argtypes = [
        wintypes.HANDLE, ctypes.POINTER(PROCESS_MEMORY_COUNTERS_EX), wintypes.DWORD,
    ]
    get_process_memory_info.restype = wintypes.BOOL

    def get_windows_mem(pid):
        handle = kernel32.OpenProcess(0x0410, False, pid)
        if not handle:
            raise ctypes.WinError(ctypes.get_last_error())
        try:
            counters = PROCESS_MEMORY_COUNTERS_EX()
            counters.cb = ctypes.sizeof(counters)
            if not get_process_memory_info(handle, ctypes.byref(counters), counters.cb):
                raise ctypes.WinError(ctypes.get_last_error())
            return (counters.WorkingSetSize // 1024,
                    counters.PeakWorkingSetSize // 1024,
                    counters.PrivateUsage // 1024)
        finally:
            kernel32.CloseHandle(handle)

def get_mem(pid):
    rss, hwm = 0, 0
    try:
        with open(f"/proc/{pid}/status", "r") as f:
            for line in f:
                if line.startswith("VmRSS:"):
                    rss = int(line.split()[1])
                elif line.startswith("VmHWM:"):
                    hwm = int(line.split()[1])
    except Exception:
        pass
    return rss, hwm

def run_single(binary_path, run_idx, clean=False):
    windows = sys.platform == "win32"
    with (tempfile.TemporaryDirectory() if clean else nullcontext()) as temp_dir:
        env = os.environ.copy()
        if not windows:
            env.pop("QT_QPA_PLATFORM", None)  # Ensure real display session
            if "DISPLAY" not in env:
                env["DISPLAY"] = ":0"
        if temp_dir is not None:
            if windows:
                env.update(APPDATA=temp_dir, LOCALAPPDATA=temp_dir)
            else:
                env.update(XDG_CONFIG_HOME=temp_dir, XDG_CACHE_HOME=temp_dir)

        print(f"\n--- Run {run_idx} for {binary_path} ---")
        proc = subprocess.Popen([binary_path], cwd=os.path.dirname(binary_path), env=env)
        pid = proc.pid
        if windows:
            print(f"Spawned PID {pid}")
        else:
            print(f"Spawned PID {pid} on DISPLAY={env.get('DISPLAY')}")

        samples = []
        hwm_samples = []
        private_samples = []
        try:
            start_time = time.time()
            for s in range(1, 11):
                target_time = start_time + s
                sleep_dur = target_time - time.time()
                if sleep_dur > 0:
                    time.sleep(sleep_dur)
                if windows:
                    rss, hwm, private = get_windows_mem(pid)
                    private_samples.append(private)
                else:
                    rss, hwm = get_mem(pid)
                samples.append(rss)
                hwm_samples.append(hwm)
                if windows:
                    print(f"t={s:2d}s: WorkingSet = {rss:7d} kB  |  PeakWS = {hwm:7d} kB  |  PrivateBytes = {private:7d} kB")
                else:
                    print(f"t={s:2d}s: VmRSS = {rss:7d} kB  |  VmHWM = {hwm:7d} kB")

            final_hwm = hwm_samples[-1]
        finally:
            # Terminate process before removing its temporary profile.
            proc.terminate()
            try:
                proc.wait(timeout=3)
                print(f"Process {pid} terminated normally (code: {proc.returncode}).")
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
                print(f"Process {pid} was killed after timeout.")

        time.sleep(0.2)
        alive = proc.poll() is None if windows else os.path.exists(f"/proc/{pid}")
        print(f"Process exit confirmed: {'NO (still exists!)' if alive else 'YES (terminated)'}")

        s3 = samples[2]
        s10 = samples[9]
        if windows:
            return samples, s3, s10, final_hwm, private_samples[-1]
        return samples, s3, s10, final_hwm

def main():
    parser = argparse.ArgumentParser(description="Measure RAM over three 10-second runs.")
    parser.add_argument("binary_path", help="path to the binary to measure")
    parser.add_argument("--clean", action="store_true", help="use a temporary profile for each run")
    args = parser.parse_args()
    binary_path = os.path.abspath(args.binary_path)
    windows = sys.platform == "win32"
    print(f"============================================================")
    print(f"RAM Measurement Suite for: {binary_path}")
    if windows:
        print("Platform: Windows")
        print("Protocol: 3 runs, 1 sample/sec for 10s, reporting S3, S10, peak working set, private bytes at t=10s")
    else:
        print(f"Platform: Native X11 (DISPLAY={os.environ.get('DISPLAY', ':0')})")
        print(f"Protocol: 3 runs, 1 sample/sec for 10s, reporting S3, S10, peak VmHWM")
    print(f"============================================================")

    results = []
    for r in range(1, 4):
        results.append(run_single(binary_path, r, clean=args.clean)[1:])
        time.sleep(1.0) # brief cool down

    if windows:
        print("\n" + "="*90)
        print("SUMMARY RESULTS (kB):")
        print("Run  | S3 (t=3s) | S10 (t=10s) | Peak Working Set | Private Bytes (t=10s)")
        print("-"*90)
        for idx, (s3, s10, hwm, private) in enumerate(results, 1):
            print(f"{idx:3d}  | {s3:9d} | {s10:11d} | {hwm:16d} | {private:20d}")
        med_s3, med_s10, med_hwm, med_private = (
            int(statistics.median(values)) for values in zip(*results)
        )
        print("-"*90)
        print(f"MED  | {med_s3:9d} | {med_s10:11d} | {med_hwm:16d} | {med_private:20d}")
        print("="*90)
        print(
            f"HEADLINE: Median S3 = {med_s3:,} kB ({med_s3/1024:.2f} MB) | "
            f"Median S10 = {med_s10:,} kB ({med_s10/1024:.2f} MB) | "
            f"Median Peak Working Set = {med_hwm:,} kB ({med_hwm/1024:.2f} MB) | "
            f"Median Private Bytes (t=10s) = {med_private:,} kB ({med_private/1024:.2f} MB)"
        )
        return

    print("\n" + "="*60)
    print("SUMMARY RESULTS (kB):")
    print("Run  | S3 (t=3s) | S10 (t=10s) | Peak VmHWM")
    print("--------------------------------------------")
    s3_list, s10_list, hwm_list = [], [], []
    for idx, (s3, s10, hwm) in enumerate(results, 1):
        print(f"{idx:3d}  | {s3:9d} | {s10:11d} | {hwm:10d}")
        s3_list.append(s3)
        s10_list.append(s10)
        hwm_list.append(hwm)

    med_s3 = int(statistics.median(s3_list))
    med_s10 = int(statistics.median(s10_list))
    med_hwm = int(statistics.median(hwm_list))

    print("--------------------------------------------")
    print(f"MED  | {med_s3:9d} | {med_s10:11d} | {med_hwm:10d}")
    print("="*60)
    print(f"HEADLINE: Median S10 = {med_s10:,} kB ({med_s10/1024:.2f} MB) | Median Peak VmHWM = {med_hwm:,} kB ({med_hwm/1024:.2f} MB)")
    print(f"S3 Reference: Median S3 = {med_s3:,} kB ({med_s3/1024:.2f} MB)")

if __name__ == "__main__":
    main()
