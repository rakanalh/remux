#!/usr/bin/env python3
"""The server half of the `quota` panel, with stand-in CLIs.

report         a subscriber gets a `Loading` report at once, then both
               providers' plans, labels, percents and reset times.
cached         a second subscriber gets the same numbers at once, and no CLI
               runs a second time.
idle           without a subscriber neither a CLI nor the login shell runs.
refresh        a refresh within 10 s of the last try runs nothing, a later one
               runs both CLIs.
unsubscribed   after `UnsubscribeQuota` a refresh runs nothing and no report
               arrives.
signed_out     both signed-out replies read `SignedOut`, with no numbers.
missing        no program on PATH: `NotInstalled`.
no_config_dir  the program exists and its config directory does not:
               `NotInstalled`, the program is not run and the directory is not
               created.
hang           both CLIs hang, each with a child that ignores SIGTERM: the
               server answers a `Ping` meanwhile, the state becomes
               `Failed(Timeout)` and no stub process is left.
garbage        unreadable answers are `Failed(Unreadable)`, a CLI that ends
               without one is `Failed(Exited)`.
stale          a failure after a good answer keeps the old numbers and their age.
path_from_rc   the CLIs are on the PATH only in `.profile`, and are found.
slow_shell     the same, and the first login hangs past the limit: the CLIs are
               not found, and the next SCHEDULED fetch finds them. It waits the
               5 minutes for it, with the other cases running meanwhile.
env            the CLIs see no `REMUX*` and no agent marker, and run in `/`.
stop           `remux stop` in the middle of a run: no stub process is left.
redaction      the account id and the reply's text are not in the server's log,
               and the provider's outcome line is.

Every case asserts that only programs inside its run directory were run.

Run from the repo root:  python3 tests/frame/quota.py [case ...]
"""
import os
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from harness import Client, Server, name_of, only  # noqa: E402
from quota_stubs import (  # noqa: E402
    CLAUDE_SIGNED_OUT, CODEX_SIGNED_OUT, SYSTEM_PATH, Stubs, claude_reply, codex_reply,
    programs_run, until)
from rundirs import run_dir  # noqa: E402

MARKERS = ("CLAUDECODE", "CLAUDE_CODE_ENTRYPOINT", "CLAUDE_CODE_SESSION_ID", "CLAUDE_CODE_SSE_PORT",
           "CODEX_THREAD_ID", "AI_AGENT")
fails = []


def check(ok, label):
    print(("  PASS  " if ok else "  FAIL  ") + label)
    if not ok:
        fails.append(label)
    return ok


class Rig:
    def __init__(self, label, on_server_path=True, **stubs):
        self.label = label
        self.rundir = run_dir(f"rmx-quotaf/{label}")
        root = f"{self.rundir}/stubs"
        os.environ["PATH"] = (f"{root}/bin:" if on_server_path else "") + SYSTEM_PATH
        # As in a server started from inside a pane and an agent.
        for key in MARKERS + ("REMUX", "REMUX_SESSION", "REMUX_PANE"):
            os.environ[key] = "leaked"
        self.server = Server(self.rundir).start()
        self.stubs = Stubs(root, self.server.env["HOME"], **stubs)
        self.clients = []

    def client(self):
        c = Client(self.server.sock)
        c.hello()
        self.clients.append(c)
        return c

    def subscriber(self):
        c = self.client()
        c.send("SubscribeQuota")
        return c

    def finish(self, ran=True):
        log = self.server.log()
        programs = programs_run(log)
        check(all(p.startswith(self.rundir + "/") for p in programs) and bool(programs) == ran,
              f"{self.label}: only stubs were run ({programs})")
        check("panicked at" not in log, f"{self.label}: no panic in the log")
        for c in self.clients:
            c.close()
        if self.server.proc.poll() is None:
            self.server.stop()
        check(self.stubs.gone(), f"{self.label}: no stub process is left")


def reports(client, until_state, timeout=10.0):
    """Every report up to the first for which `until_state(providers by name)`
    holds, or up to the timeout."""
    out, end = [], time.time() + timeout
    while time.time() < end:
        for msg in client.drain(0.1):
            got = only(msg, "QuotaReport")
            if got:
                out.append({p["name"]: p for p in got["providers"]})
                if until_state(out[-1]):
                    return out
    return out


def states(report):
    return {name: p["state"] for name, p in report.items()}


def settled(report):
    return all(p["state"] != "Loading" for p in report.values())


def numbers(report):
    return {name: (p["plan"], [(w["label"], w["used_percent"]) for w in p["windows"]])
            for name, p in report.items()}


NUMBERS = {"Claude": ("max", [("5h", 31), ("week", 92)]), "Codex": ("free", [("30d", 0)])}


def ready(client):
    got = reports(client, settled)
    if not got or not check(numbers(got[-1]) == NUMBERS, f"fixture: both are ready ({got[-1:]})"):
        raise SystemExit("ABORT: the stubs never answered; every check after it would be vacuous")
    return got


def case_report():
    rig = Rig("report")
    c = rig.subscriber()
    got = ready(c)
    check(states(got[0]) == {"Claude": "Loading", "Codex": "Loading"},
          f"report: the first report comes before any run ended ({states(got[0])})")
    last = got[-1]
    check(states(last) == {"Claude": "Ready", "Codex": "Ready"}, f"report: {states(last)}")
    left = [w["resets_in_ms"] / 1000 for p in last.values() for w in p["windows"]]
    want = [7800, 3 * 86400 + 60, 21 * 86400 + 60]
    check(all(0 <= w - x < 15 for w, x in zip(want, left)) and len(left) == 3,
          f"report: the time left to each reset ({left})")
    check(all(0 <= p["age_ms"] < 10_000 for p in last.values()), "report: the numbers are new")
    rig.finish()


def case_cached():
    rig = Rig("cached")
    ready(rig.subscriber())
    second = rig.subscriber()
    got = reports(second, lambda r: True, timeout=2)
    check(bool(got) and numbers(got[0]) == NUMBERS, f"cached: the second subscriber's first report ({got})")
    second.drain(1.5)
    calls = [rig.stubs.calls(n) for n in ("claude", "codex", "shell")]
    check(calls == [1, 1, 1], f"cached: each program ran once ({calls})")
    rig.finish()


def case_idle():
    rig = Rig("idle")
    c = rig.client()
    c.send("RefreshQuota")
    c.send("SubscribeAgents")
    c.drain(2.0)
    check(rig.stubs.read("calls") == "", f"idle: nothing ran ({rig.stubs.read('calls')!r})")
    ready(rig.subscriber())
    rig.finish()


def case_refresh():
    rig = Rig("refresh")
    c = rig.subscriber()
    started = time.time()
    ready(c)
    rig.stubs.reply("claude", claude_reply([("session", 55, 600)]))
    c.send("RefreshQuota")
    c.drain(1.5)
    check(rig.stubs.calls("claude") == 1, "refresh: one right after a run is ignored")
    c.drain(max(0.0, started + 11 - time.time()))
    c.send("RefreshQuota")
    got = reports(c, lambda r: r["Claude"]["windows"][0]["used_percent"] == 55)
    check(bool(got) and got[-1]["Claude"]["windows"][0]["used_percent"] == 55,
          f"refresh: after 10 s it fetches the new numbers ({got[-1:]})")
    check(until(lambda: rig.stubs.calls("codex") == 2), "refresh: for both providers")
    check(rig.stubs.calls("shell") == 2, "refresh: the shell is asked again")
    rig.finish()


def case_unsubscribed():
    rig = Rig("unsubscribed")
    c = rig.subscriber()
    started = time.time()
    ready(c)
    c.send("UnsubscribeQuota")
    c.drain(max(0.0, started + 11 - time.time()))
    c.send("RefreshQuota")
    late = [m for m in c.drain(2.0) if name_of(m) == "QuotaReport"]
    check(rig.stubs.calls("claude") == 1 and not late, f"unsubscribed: no run and no report ({late})")
    c.send("SubscribeQuota")
    c.send("RefreshQuota")
    check(until(lambda: rig.stubs.calls("claude") == 2), "unsubscribed: the same refresh runs once subscribed")
    rig.finish()


def case_signed_out():
    rig = Rig("signed_out")
    rig.stubs.reply("claude", CLAUDE_SIGNED_OUT)
    rig.stubs.reply("codex", CODEX_SIGNED_OUT)
    got = reports(rig.subscriber(), settled)[-1]
    check(states(got) == {"Claude": "SignedOut", "Codex": "SignedOut"}, f"signed_out: {states(got)}")
    check(numbers(got) == {"Claude": (None, []), "Codex": (None, [])}, "signed_out: no numbers")
    rig.finish()


def case_missing():
    rig = Rig("missing")
    rig.stubs.remove("claude")
    rig.stubs.remove("codex")
    got = reports(rig.subscriber(), settled)[-1]
    check(states(got) == {"Claude": "NotInstalled", "Codex": "NotInstalled"}, f"missing: {states(got)}")
    rig.finish(ran=False)


def case_no_config_dir():
    rig = Rig("no_config_dir", config_dirs=("codex",))
    got = reports(rig.subscriber(), settled)[-1]
    check(states(got) == {"Claude": "NotInstalled", "Codex": "Ready"}, f"no_config_dir: {states(got)}")
    check(rig.stubs.calls("claude") == 0, "no_config_dir: the program is not run")
    check(not os.path.exists(f"{rig.stubs.home}/.claude"), "no_config_dir: the directory is not created")
    rig.finish()


def case_hang():
    rig = Rig("hang")
    rig.stubs.mode("claude", "hang")
    rig.stubs.mode("codex", "hang")
    c = rig.subscriber()
    started = time.time()
    check(until(lambda: rig.stubs.calls("claude") + rig.stubs.calls("codex") == 2) and rig.stubs.alive(),
          "hang: fixture: both stubs hang")
    c.send({"Ping": {"nonce": 77}})
    asked = time.time()
    pong = None
    while pong is None and time.time() < asked + 5:
        pong = next((m for m in c.drain(0.1) if name_of(m) == "Pong"), None)
    check(pong is not None and rig.stubs.alive(),
          f"hang: the server answers meanwhile ({time.time() - asked:.1f} s)")
    got = reports(c, settled, timeout=26)
    took = time.time() - started
    check(bool(got) and all(s == {"Failed": "Timeout"} for s in states(got[-1]).values()) and 18 < took < 26,
          f"hang: both time out after {took:.0f} s ({got and states(got[-1])})")
    check(rig.stubs.gone(), "hang: the stubs and their children are gone while the server runs on")
    rig.finish()


def case_garbage():
    rig = Rig("garbage")
    rig.stubs.reply("claude", "\x00\xff nonsense\n" + claude_reply([("session", "many", 60)]))
    rig.stubs.mode("codex", "exit")
    got = reports(rig.subscriber(), settled)[-1]
    check(states(got) == {"Claude": {"Failed": "Unreadable"}, "Codex": {"Failed": "Exited"}},
          f"garbage: {states(got)}")
    rig.finish()


def case_stale():
    rig = Rig("stale")
    c = rig.subscriber()
    started = time.time()
    ready(c)
    rig.stubs.mode("claude", "exit")
    c.drain(max(0.0, started + 11 - time.time()))
    c.send("RefreshQuota")
    got = reports(c, lambda r: r["Claude"]["state"] != "Ready")[-1]["Claude"]
    check(got["state"] == {"Failed": "Exited"} and got["windows"][0]["used_percent"] == 31,
          f"stale: failed, with the old numbers ({got})")
    check(got["age_ms"] > 8000, f"stale: and their age ({got['age_ms']} ms)")
    rig.finish()


def case_path_from_rc():
    rig = Rig("path_from_rc", on_server_path=False)
    ready(rig.subscriber())
    rig.finish()


def start_slow_shell():
    rig = Rig("slow_shell", on_server_path=False, slow_once=True)
    rig.first = rig.subscriber()
    rig.started = time.time()
    return rig


def finish_slow_shell(rig):
    first = reports(rig.first, settled, timeout=30)
    check(bool(first) and set(states(first[-1]).values()) == {"NotInstalled"},
          f"slow_shell: fixture: the first round finds nothing ({first and states(first[-1])})")
    got = reports(rig.first, lambda r: set(states(r).values()) == {"Ready"},
                  timeout=rig.started + 330 - time.time())
    check(bool(got) and numbers(got[-1]) == NUMBERS,
          f"slow_shell: the next scheduled fetch asks the shell again ({got and states(got[-1])})")
    check(rig.server.log().count("the login shell did not report") == 1, "slow_shell: logged once")
    rig.finish()


def case_env():
    rig = Rig("env")
    ready(rig.subscriber())
    for name in ("claude", "codex"):
        keys = {line.split("=", 1)[0] for line in rig.stubs.read(f"env.{name}").splitlines()}
        leaked = [k for k in keys if k.startswith("REMUX") or k in MARKERS]
        check("HOME" in keys and not leaked, f"env: {name} sees no pane and no agent ({leaked})")
        check(rig.stubs.read(f"cwd.{name}") == "/\n", f"env: {name} runs in /")
    rig.finish()


def case_stop():
    rig = Rig("stop")
    rig.stubs.mode("claude", "hang")
    rig.stubs.mode("codex", "hang")
    rig.subscriber()
    check(until(lambda: rig.stubs.calls("claude") + rig.stubs.calls("codex") == 2) and rig.stubs.alive(),
          "stop: fixture: both stubs hang")
    started = time.time()
    rig.server.stop()
    check(time.time() - started < 8, f"stop: the server does not wait for the run ({time.time() - started:.1f} s)")
    check(rig.stubs.gone(), "stop: the stubs and their children are gone")
    rig.finish(ran=False)


def case_redaction():
    rig = Rig("redaction")
    secrets = ("acct-5f0c-secret", "reply-text-secret", "accountId", "usedPercent", "utilization")
    rig.stubs.reply("codex", codex_reply((0, 43200, 21 * 86400), account=secrets[0]))
    rig.stubs.reply("claude", claude_reply([("session", 31, 7800), ("weekly_all", 92, 900)], extra=secrets[1]))
    ready(rig.subscriber())
    log = rig.server.log()
    found = [s for s in secrets if s in log]
    check(not found, f"redaction: no part of a reply is in the log ({found})")
    for name in ("Claude", "Codex"):
        check(f"quota: {name} is Ready after " in log, f"redaction: {name}'s outcome is in the log")
    rig.finish()


CASES = [(k[5:], v) for k, v in list(globals().items()) if k.startswith("case_")]


def main():
    known = [name for name, _ in CASES] + ["slow_shell"]
    wanted = sys.argv[1:] or known
    unknown = set(wanted) - set(known)
    if unknown:
        raise SystemExit(f"unknown cases: {sorted(unknown)}")
    slow = start_slow_shell() if "slow_shell" in wanted else None
    for name, run in CASES:
        if name in wanted:
            print(f"== {name}")
            run()
    if slow:
        print("== slow_shell")
        finish_slow_shell(slow)
    print(f"\n{len(fails)} FAILED" if fails else "\nALL PASS")
    for f in fails:
        print("  " + f)
    sys.exit(1 if fails else 0)


if __name__ == "__main__":
    main()
