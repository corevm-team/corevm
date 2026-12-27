"""Allow only libcorevm's local version bump in the isolated worker workspace."""
from pathlib import Path
import subprocess
import tomllib

lock = Path("Cargo.lock")
original = lock.read_bytes()
expected = tomllib.loads(original.decode())
local, = (pkg for pkg in expected["package"]
          if pkg["name"] == "libcorevm" and "source" not in pkg)
local["version"] = tomllib.loads(Path("../../libs/libcorevm/Cargo.toml").read_text())["package"]["version"]
try:
    subprocess.run(["cargo", "update", "--workspace"], check=True)
    if tomllib.loads(lock.read_text()) != expected:
        raise SystemExit("Unexpected vmm-vgpu dependency change. Review the pinned worker lock.")
except BaseException:
    lock.write_bytes(original)
    raise
