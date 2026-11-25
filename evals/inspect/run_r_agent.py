"""Launch R in a PTY and approve its tool prompts inside the eval container only."""

import argparse
import os
import pty
import select
import signal
import subprocess
import sys
import time


APPROVAL_MARKER = "y + Enter：批准一次".encode()
MAX_OUTPUT = 8 * 1024 * 1024


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--max-steps", type=int, required=True)
    parser.add_argument("--timeout", type=int, required=True)
    parser.add_argument("--prompt", required=True)
    args = parser.parse_args()
    if args.max_steps < 1 or args.timeout < 1:
        parser.error("limits must be positive")

    master, slave = pty.openpty()
    command = [
        "/usr/local/bin/R", "--provider", "maas", "--workspace", "/workspace",
        "--model", "inspect", "--max-steps", str(args.max_steps),
        "--run-timeout", str(args.timeout), args.prompt,
    ]
    process = subprocess.Popen(
        command, stdin=slave, stdout=slave, stderr=slave,
        cwd="/workspace", start_new_session=True,
    )
    os.close(slave)
    output = bytearray()
    scanned = 0
    deadline = time.monotonic() + args.timeout + 10
    try:
        while True:
            if time.monotonic() >= deadline:
                raise TimeoutError("r-agent exceeded evaluation timeout")
            ready, _, _ = select.select([master], [], [], 0.2)
            if ready:
                try:
                    chunk = os.read(master, 65536)
                except OSError:  # PTY EOF on Linux
                    break
                if not chunk:
                    break
                output.extend(chunk)
                if len(output) > MAX_OUTPUT:
                    raise RuntimeError("r-agent output exceeded 8 MiB")
                while True:
                    found = output.find(APPROVAL_MARKER, scanned)
                    if found < 0:
                        break
                    # Crossterm raw mode expects carriage return for Enter.
                    os.write(master, b"y\r")
                    scanned = found + len(APPROVAL_MARKER)
            elif process.poll() is not None:
                # Drain remaining PTY output before returning.
                continue
        code = process.wait(timeout=5)
        sys.stdout.buffer.write(output)
        return code
    except (TimeoutError, RuntimeError) as error:
        print(error, file=sys.stderr)
        return 124
    finally:
        if process.poll() is None:
            os.killpg(process.pid, signal.SIGKILL)
            process.wait()
        os.close(master)


if __name__ == "__main__":
    raise SystemExit(main())
