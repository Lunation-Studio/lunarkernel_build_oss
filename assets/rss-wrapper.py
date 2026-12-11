import json, resource, subprocess, sys
out, cgroup = sys.argv[1], sys.argv[2] == "1"
code = subprocess.call(sys.argv[3:])
peak = None
if cgroup:
    try:
        with open("/sys/fs/cgroup/memory.peak") as f:
            peak = int(f.read())
    except Exception:
        pass
with open(out, "w") as f:
    json.dump({"max_rss_kb": resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss, "cgroup_peak_bytes": peak}, f)
sys.exit(code if code >= 0 else 128 - code)
