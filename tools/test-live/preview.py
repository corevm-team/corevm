"""Publish QEMU frames on a dedicated, local QMP connection."""
import json
import socket
import tempfile
import threading
import time
import uuid
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2] / "dist/test-live"


class VMPreview:
    def __init__(self, name):
        self.data = dict(name=name, kind="vm", started=time.time(), status="running",
                         step="QEMU startet", events=[])
        self.stop = threading.Event()
        self.lock = threading.RLock()
        self.key = uuid.uuid4().hex
        self.temp = tempfile.TemporaryDirectory(prefix="corevm-view-")
        self.sock = Path(self.temp.name) / "qmp"
        self.args = ["-qmp", f"unix:{self.sock},server=on,wait=off"]
        self.worker = threading.Thread(target=self.capture, daemon=True)

    def __enter__(self):
        ROOT.mkdir(parents=True, exist_ok=True)
        self.step("QEMU startet")
        self.worker.start()
        return self

    def publish(self):
        with self.lock:
            tmp = ROOT / (self.key + ".tmp")
            tmp.write_text(json.dumps(self.data))
            tmp.replace(tmp.with_suffix(".json"))

    def step(self, text):
        with self.lock:
            self.data["step"] = text
            self.data["events"] = (self.data["events"] + [[time.time(), text]])[-25:]
            self.publish()

    def finish(self, ok, text):
        with self.lock:
            self.data["status"] = "passed" if ok else "failed"
            self.step(text)

    def __exit__(self, exc, *_):
        self.stop.set()
        self.worker.join(3)
        if self.data["status"] == "running":
            self.data["status"] = "ended" if exc is None else "failed"
            self.step("Beendet" if exc is None else "Test abgebrochen")
        self.temp.cleanup()

    def capture(self):
        temp = ROOT / (self.key + ".partial")
        while not self.stop.is_set():
            try:
                with socket.socket(socket.AF_UNIX) as sock:
                    sock.settimeout(2)
                    sock.connect(str(self.sock))
                    with sock.makefile("rwb", buffering=0) as stream:
                        json.loads(stream.readline())

                        def call(cmd, **args):
                            sock.sendall(json.dumps(dict(execute=cmd, arguments=args)).encode() + b'\n')
                            while True:
                                msg = json.loads(stream.readline())
                                if "error" in msg:
                                    raise ValueError(msg["error"])
                                if "return" in msg:
                                    return

                        call("qmp_capabilities")
                        if self.data["step"] == "QEMU startet":
                            self.step("Konsole verbunden")
                        while not self.stop.is_set():
                            call("screendump", filename=str(temp), format="png")
                            temp.replace(temp.with_suffix(".png"))
                            self.publish()
                            self.stop.wait(.55)
            except (OSError, ValueError):
                self.stop.wait(.35)
        temp.unlink(missing_ok=True)
