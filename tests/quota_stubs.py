"""Stand-in `claude` and `codex` for the quota harnesses.

The developer's real CLIs must never run. The stubs' directory is first on the
server's `PATH`, and again in the throwaway HOME's `.profile` and `.zprofile`,
because the server asks a login shell for its `PATH` and `/etc/profile` may
rebuild it. `programs_run` reads back, from the server's log, what was run.

Each stub holds the write end of one FIFO open for as long as it or any child of
it lives, so `alive()` needs no process table and no signal.
"""
import json
import os
import re
import time

SYSTEM_PATH = "/usr/bin:/bin:/usr/sbin:/sbin"

STUB = """#!/bin/sh
exec 9>{root}/live
echo {name} >> {root}/calls
env > {root}/env.{name}
pwd > {root}/cwd.{name}
case "$(cat {root}/mode.{name})" in
hang)
    sh -c 'trap "" TERM HUP INT; while :; do sleep 300; done' &
    while :; do sleep 300; done ;;
exit) exit 3 ;;
esac
read -r first; read -r second
cat {root}/reply.{name}
cat > /dev/null
"""


def iso(seconds_ahead):
    return time.strftime("%Y-%m-%dT%H:%M:%S", time.gmtime(time.time() + seconds_ahead)) + ".250000+00:00"


def claude_reply(limits, plan="max", extra=""):
    """`limits` is a list of `(kind, percent, seconds until reset)`."""
    usage = {
        "subscription_type": plan,
        "rate_limits_available": True,
        "note": extra,
        "rate_limits": {"limits": [
            {"kind": k, "percent": p, "resets_at": iso(s)} for k, p, s in limits]},
    }
    return _claude(usage)


def _claude(usage):
    return "\n".join(json.dumps(m) for m in (
        {"type": "control_response", "response": {"subtype": "success", "request_id": "1", "response": {}}},
        {"type": "system", "subtype": "status"},
        {"type": "control_response", "response": {"subtype": "success", "request_id": "2", "response": usage}},
    )) + "\n"


CLAUDE_SIGNED_OUT = _claude({"subscription_type": None, "rate_limits_available": False, "rate_limits": None})


def codex_reply(primary, secondary=None, plan="free", account="acct"):
    """`primary` and `secondary` are `(percent, minutes, seconds until reset)`."""
    def window(w):
        return w and {"usedPercent": w[0], "windowDurationMins": w[1], "resetsAt": int(time.time() + w[2])}
    return "\n".join(json.dumps(m) for m in (
        {"id": 1, "result": {"userAgent": "stub"}},
        {"method": "remoteControl/status/changed", "params": {}},
        {"id": 2, "result": {"accountId": account, "rateLimits": {
            "primary": window(primary), "secondary": window(secondary), "planType": plan}}},
    )) + "\n"


CODEX_SIGNED_OUT = json.dumps(
    {"id": 2, "error": {"code": -32600, "message": "codex account authentication required to read rate limits"}}) + "\n"


class Stubs:
    """Stubs for one server, whose HOME is `home`. Everything is in `root`."""

    def __init__(self, root, home, on_path=True, slow_once=False, config_dirs=("claude", "codex")):
        self.root, self.home = root, home
        self.bin = f"{root}/bin"
        os.makedirs(self.bin)
        os.makedirs(home, exist_ok=True)
        os.mkfifo(f"{root}/live")
        self._live = os.open(f"{root}/live", os.O_RDONLY | os.O_NONBLOCK)
        for name in ("claude", "codex"):
            self.install(name)
            self.mode(name, "reply")
        for name in config_dirs:
            os.makedirs(f"{home}/.{name}", exist_ok=True)
        self.reply("claude", claude_reply([("session", 31, 7800), ("weekly_all", 92, 3 * 86400 + 60)]))
        self.reply("codex", codex_reply((0, 43200, 21 * 86400 + 60)))
        for profile in (".profile", ".zprofile"):
            with open(f"{home}/{profile}", "w") as f:
                f.write(f"echo shell >> {root}/calls\necho profile noise\n")
                if slow_once:
                    f.write(f"[ -e {root}/slept ] || {{ : > {root}/slept; sleep 60; }}\n")
                if on_path:
                    f.write(f"PATH={self.bin}:$PATH\nexport PATH\n")

    def install(self, name):
        path = f"{self.bin}/{name}"
        with open(path, "w") as f:
            f.write(STUB.format(root=self.root, name=name))
        os.chmod(path, 0o755)

    def remove(self, name):
        os.unlink(f"{self.bin}/{name}")

    def _put(self, name, text):
        # Replaced whole, because a stub may be reading it.
        with open(f"{self.root}/{name}.new", "w") as f:
            f.write(text)
        os.rename(f"{self.root}/{name}.new", f"{self.root}/{name}")

    def mode(self, name, mode):
        self._put(f"mode.{name}", mode)

    def reply(self, name, text):
        self._put(f"reply.{name}", text)

    def read(self, name):
        path = f"{self.root}/{name}"
        return open(path).read() if os.path.exists(path) else ""

    def calls(self, name):
        return self.read("calls").split().count(name)

    def alive(self):
        """Whether any stub process, or a child of one, is still running."""
        try:
            return os.read(self._live, 1) != b""
        except BlockingIOError:
            return True

    def gone(self, timeout=5.0):
        return until(lambda: not self.alive(), timeout)


def until(cond, timeout=10.0, step=0.05):
    end = time.time() + timeout
    while time.time() < end:
        if cond():
            return True
        time.sleep(step)
    return bool(cond())


PROGRAM = re.compile(r"quota: \w+ is .* after \d+ ms \((/[^)]*)\)")


def programs_run(server_log):
    return PROGRAM.findall(server_log)
