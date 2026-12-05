#!/usr/bin/env python3
import sys
import os
import time
import subprocess
import statistics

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

def run_single(binary_path, run_idx):
    env = os.environ.copy()
    env.pop("QT_QPA_PLATFORM", None)  # Ensure real display session
    if "DISPLAY" not in env:
        env["DISPLAY"] = ":0"

    print(f"\n--- Run {run_idx} for {binary_path} ---")
    proc = subprocess.Popen([binary_path], cwd=os.path.dirname(binary_path), env=env)
    pid = proc.pid
    print(f"Spawned PID {pid} on DISPLAY={env.get('DISPLAY')}")

    samples = []
    hwm_samples = []
    start_time = time.time()
    for s in range(1, 11):
        target_time = start_time + s
        sleep_dur = target_time - time.time()
        if sleep_dur > 0:
            time.sleep(sleep_dur)
        rss, hwm = get_mem(pid)
        samples.append(rss)
        hwm_samples.append(hwm)
        print(f"t={s:2d}s: VmRSS = {rss:7d} kB  |  VmHWM = {hwm:7d} kB")

    final_hwm = hwm_samples[-1]
    
    # Terminate process
    proc.terminate()
    try:
        proc.wait(timeout=3)
        print(f"Process {pid} terminated normally (code: {proc.returncode}).")
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait()
        print(f"Process {pid} was killed after timeout.")

    time.sleep(0.2)
    alive = os.path.exists(f"/proc/{pid}")
    print(f"Process exit confirmed: {'NO (still exists!)' if alive else 'YES (terminated)'}")

    s3 = samples[2]
    s10 = samples[9]
    return samples, s3, s10, final_hwm

def main():
    if len(sys.argv) < 2:
        print("Usage: python3 measure_runs.py <path_to_binary>")
        sys.exit(1)

    binary_path = os.path.abspath(sys.argv[1])
    print(f"============================================================")
    print(f"RAM Measurement Suite for: {binary_path}")
    print(f"Platform: Native X11 (DISPLAY={os.environ.get('DISPLAY', ':0')})")
    print(f"Protocol: 3 runs, 1 sample/sec for 10s, reporting S3, S10, peak VmHWM")
    print(f"============================================================")

    results = []
    for r in range(1, 4):
        samples, s3, s10, hwm = run_single(binary_path, r)
        results.append((s3, s10, hwm))
        time.sleep(1.0) # brief cool down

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
