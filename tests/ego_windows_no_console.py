import ctypes as c
from ctypes import wintypes as w
from pathlib import Path
import subprocess
import sys
import time

user = c.WinDLL("user32", use_last_error=True)
callback_type = c.WINFUNCTYPE(w.BOOL, w.HWND, w.LPARAM)
user.EnumWindows.argtypes = [callback_type, w.LPARAM]
user.IsWindowVisible.argtypes = [w.HWND]
user.GetClassNameW.argtypes = [w.HWND, w.LPWSTR, c.c_int]
user.GetWindowTextW.argtypes = [w.HWND, w.LPWSTR, c.c_int]
user.GetWindowThreadProcessId.argtypes = [w.HWND, c.POINTER(w.DWORD)]

def visible_ego_consoles():
    matches = set()
    @callback_type
    def collect(hwnd, _):
        if user.IsWindowVisible(hwnd):
            title, kind, pid = c.create_unicode_buffer(512), c.create_unicode_buffer(128), w.DWORD()
            user.GetClassNameW(hwnd, kind, len(kind))
            if kind.value in {"CASCADIA_HOSTING_WINDOW_CLASS", "ConsoleWindowClass"}:
                user.GetWindowTextW(hwnd, title, len(title))
                if "ego-browser" in title.value.lower():
                    user.GetWindowThreadProcessId(hwnd, c.byref(pid))
                    matches.add((hwnd, pid.value, kind.value))
        return True
    user.EnumWindows(collect, 0)
    return matches

def sample(command):
    baseline = visible_ego_consoles()
    child = subprocess.Popen(command, creationflags=subprocess.CREATE_NO_WINDOW,
                             stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    sightings = set()
    scans = 0
    deadline = time.monotonic() + 90
    while child.poll() is None:
        sightings.update(visible_ego_consoles() - baseline)
        scans += 1
        if time.monotonic() >= deadline:
            child.kill()
            raise TimeoutError("ego QA process timed out")
        time.sleep(.004)
    print(child.communicate()[0].decode("utf-8", "replace"), end="")
    print(f"visible_ego_windows={len(sightings)} scans={scans} exit={child.returncode}")
    if child.returncode or sightings:
        raise SystemExit(1)

binary = Path(sys.argv[1])
sample([str(binary), "--ignored", "--exact", "ego_bridge::tests::live_repeated_ego_probes"])
