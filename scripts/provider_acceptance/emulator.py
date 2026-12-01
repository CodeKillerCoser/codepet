"""Start a read-only Android virtual device and address only its assigned serial."""
import re
import socket
import subprocess
import time


def boot_avd(name, stack, log):
    stream = stack.enter_context(log.open("w"))
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen(1)
        listener.settimeout(1)
        process = subprocess.Popen(["emulator", "-avd", name, "-read-only", "-no-snapshot",
                                    "-no-window", "-no-audio", "-report-console",
                                    f"tcp:{listener.getsockname()[1]},max=30"],
                                   stdout=stream, stderr=stream)

        def stop():
            if process.poll() is None:
                process.terminate()
                try:
                    process.wait(timeout=20)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()
        stack.callback(stop)
        end = time.monotonic() + 90
        while True:
            if process.poll() is not None or time.monotonic() > end:
                raise RuntimeError(f"AVD {name} failed to launch. See {log}")
            try:
                connection, _ = listener.accept()
                break
            except socket.timeout:
                continue
        with connection:
            connection.settimeout(5)
            with connection.makefile("rb") as data:
                port = data.read(16).strip()
            if not re.fullmatch(rb"[0-9]{1,5}", port):
                raise RuntimeError("Invalid emulator console port")
    device = "emulator-" + port.decode()
    end = time.monotonic() + 180
    while process.poll() is None and time.monotonic() < end:
        check = subprocess.run(["adb", "-s", device, "shell", "getprop", "sys.boot_completed"],
                               capture_output=True, timeout=10)
        if check.stdout.strip() == b"1":
            return device
        time.sleep(1)
    raise RuntimeError(f"AVD {name} failed to boot. See {log}")
