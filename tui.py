#!/usr/bin/env python3
"""Terminal dashboard for DeepAI bridge accounts.

Keys: a add+launch account, l launch selected, p pin/unpin preferred,
r refresh, j/k or arrows move, q quit. TUI actions never send model turns,
so adding/pinning an account does not consume model quota.
"""
import curses
import json
import os
import sys
import time
import urllib.parse
import urllib.request

BASE = os.environ.get("DEEPAI_KEYD_URL", "http://127.0.0.1:8797").rstrip("/")


def api(path, data=None, timeout=30):
    url = BASE + path
    if data is not None:
        req = urllib.request.Request(
            url, data=json.dumps(data).encode(), method="POST",
            headers={"Content-Type": "application/json"})
    else:
        req = url
    with urllib.request.urlopen(req, timeout=timeout) as r:
        return json.load(r)


def fmt_time(ts):
    if not ts:
        return "-"
    return time.strftime("%H:%M:%S", time.localtime(ts))


def fmt_until(ts):
    if not ts:
        return "-"
    lt = time.localtime(ts)
    now = time.localtime()
    if (lt.tm_year, lt.tm_yday) == (now.tm_year, now.tm_yday):
        return time.strftime("%H:%M:%S", lt)
    return time.strftime("%m-%d %H:%M", lt)


def model_label(m):
    return "all" if m == "*" else m


def snapshot():
    a = api("/accounts")
    pref = a.get("preferred")
    print("preferred: %s" % (pref or "-"))
    for x in a.get("accounts", []):
        q = ",".join("%s@%s" % (model_label(m), fmt_until(v["until"]))
                     for m, v in (x.get("quota") or {}).items())
        ov = ",".join("%s@%s" % (model_label(m), fmt_until(v["until"]))
                      for m, v in (x.get("overload") or {}).items())
        print("%-12s %-16s %-8s %-5s pid=%-8s last_used=%-8s empty=%-20s overload=%-16s err=%s%s"
              % (x["id"], x.get("username") or "-", x["state"], "PIN" if x.get("preferred") else "-",
                 x.get("pid") or "-", fmt_time(x.get("last_used")),
                 q or "-", ov or "-", (x.get("last_error") or "-")[:40],
                 " hits=%s/%s" % (x.get("quota_hits", 0), x.get("overload_hits", 0))
                 if x.get("quota_hits") or x.get("overload_hits") else ""))


def tui(stdscr):
    curses.curs_set(0)
    stdscr.timeout(300)
    use_color = False
    if curses.has_colors():
        curses.start_color()
        curses.use_default_colors()
        for n, fg in ((1, curses.COLOR_GREEN), (2, curses.COLOR_YELLOW),
                      (3, curses.COLOR_RED), (4, curses.COLOR_CYAN),
                      (5, curses.COLOR_WHITE)):
            curses.init_pair(n, fg, -1)
        use_color = True

    sel = 0
    message = "a add | l launch | p pin | j/k move | q quit"
    accounts = []
    preferred = None
    last_fetch = 0.0

    def style(state):
        if not use_color:
            return 0
        return curses.color_pair({"ready": 1, "quota": 2, "overload": 2,
                                  "empty": 3, "stopped": 3,
                                  "running": 4}.get(state, 5))

    def fetch():
        nonlocal accounts, preferred, message
        try:
            data = api("/accounts", timeout=3)
            accounts = data.get("accounts", [])
            preferred = data.get("preferred")
        except Exception as e:
            message = "keyd error: %s" % e

    def prompt(label):
        stdscr.nodelay(False)
        curses.echo()
        curses.curs_set(1)
        h, w = stdscr.getmaxyx()
        stdscr.move(h - 1, 0)
        stdscr.clrtoeol()
        stdscr.addstr(h - 1, 0, label[:w - 1])
        stdscr.refresh()
        try:
            return stdscr.getstr(h - 1, min(len(label), w - 2), 40).decode().strip()
        except Exception:
            return ""
        finally:
            curses.noecho()
            curses.curs_set(0)
            stdscr.timeout(300)

    while True:
        now = time.time()
        if now - last_fetch >= 1.0:
            fetch()
            last_fetch = now
        if sel >= len(accounts):
            sel = max(0, len(accounts) - 1)

        stdscr.erase()
        h, w = stdscr.getmaxyx()
        ready = sum(1 for x in accounts if x["state"] == "ready")
        running = sum(1 for x in accounts if x.get("running"))
        blocked = sum(1 for x in accounts if x["state"] in ("quota", "empty"))
        overloaded = sum(1 for x in accounts if x.get("overload"))
        title = " DeepAI Accounts  %d ready / %d running / %d empty / %d overloaded  " % (
            ready, running, blocked, overloaded)
        stdscr.addstr(0, 0, title[:w - 1].ljust(w - 1), curses.A_REVERSE)

        cols = "%-2s %-12s %-16s %-8s %-7s %-8s %-9s %-9s %s"
        header = cols % ("", "ACCOUNT", "USERNAME", "STATE", "PIN", "PID",
                         "LAST USED", "QUOTA HIT", "DETAIL")
        if h > 2:
            stdscr.addstr(1, 0, header[:w - 1], curses.A_BOLD)
        max_rows = max(1, h - 4)
        start = 0
        if sel >= max_rows:
            start = sel - max_rows + 1
        for i, x in enumerate(accounts[start:start + max_rows], start):
            y = 2 + (i - start)
            q = x.get("quota") or {}
            ov = x.get("overload") or {}
            if q:
                detail = "empty: " + ", ".join(
                    "%s until %s" % (model_label(m), fmt_until(v.get("until")))
                    for m, v in q.items())
            elif ov:
                detail = "overload: " + ", ".join(
                    "%s until %s" % (model_label(m), fmt_until(v.get("until")))
                    for m, v in ov.items())
            elif x.get("last_error"):
                detail = "err: " + str(x["last_error"])
            else:
                detail = x.get("home", "")
            row = cols % (
                ">" if i == sel else "",
                x["id"],
                x.get("username") or "-",
                x["state"],
                "*" if x.get("preferred") else "",
                x.get("pid") or "-",
                fmt_time(x.get("last_used")),
                x.get("quota_hits") or 0,
                detail,
            )
            row = row[:w - 1]
            if i == sel:
                stdscr.addstr(y, 0, row.ljust(w - 1), curses.A_REVERSE)
            else:
                stdscr.addstr(y, 0, row[:18], style(x["state"]))
                stdscr.addstr(y, 18, row[18:])
        if not accounts:
            stdscr.addstr(2, 0, "no accounts yet - press a to add one")

        if h >= 2:
            stdscr.addstr(h - 2, 0, ("preferred: " + (preferred or "-"))[:w - 1],
                          curses.A_DIM)
        stdscr.addstr(h - 1, 0, message[:w - 1], curses.A_BOLD)
        stdscr.refresh()

        ch = stdscr.getch()
        if ch == -1:
            continue
        if ch in (ord("q"), ord("Q")):
            return
        if ch in (curses.KEY_DOWN, ord("j")):
            if accounts:
                sel = min(len(accounts) - 1, sel + 1)
        elif ch in (curses.KEY_UP, ord("k")):
            sel = max(0, sel - 1)
        elif ch in (ord("r"), ord("R")):
            fetch()
            last_fetch = time.time()
            message = "refreshed"
        elif ch in (ord("a"), ord("A")):
            aid = prompt("new account id: ")
            if aid:
                try:
                    api("/accounts/add", {"account": aid, "launch": True})
                    message = ("added %s; log in in the new DeepAI Code window "
                               "(no model call made)" % aid)
                    fetch()
                    preferred = preferred
                except Exception as e:
                    message = "add failed: %s" % e
        elif ch in (ord("l"), ord("L")):
            if accounts:
                aid = accounts[sel]["id"]
                message = "launching %s..." % aid
                stdscr.addstr(h - 1, 0, message[:w - 1])
                stdscr.refresh()
                try:
                    r = api("/launch?account=" + urllib.parse.quote(aid))
                    message = "launched %s pid=%s" % (aid, r.get("pid") or "-")
                    fetch()
                except Exception as e:
                    message = "launch failed: %s" % e
        elif ch in (ord("p"), ord("P")):
            if accounts:
                x = accounts[sel]
                try:
                    if x.get("preferred"):
                        r = api("/pin", {"account": ""})
                        message = "unpinned %s" % x["id"]
                    else:
                        r = api("/pin", {"account": x["id"]})
                        message = "pinned %s (skipped automatically when quota-blocked)" % x["id"]
                    preferred = r.get("preferred")
                    fetch()
                except Exception as e:
                    message = "pin failed: %s" % e


def main():
    if "--snapshot" in sys.argv[1:]:
        snapshot()
        return
    try:
        curses.wrapper(tui)
    except KeyboardInterrupt:
        pass


if __name__ == "__main__":
    main()
