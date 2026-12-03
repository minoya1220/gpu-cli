"""Per-caller daily spend cap: estimated cost of each launch in the last 24 hours.

Each launch reserves the most it may rent at per hour (the price of the third
cheapest offer matching its filters, so each of gpu's two retries has another
machine under it, or the price of the offer it names) times its lifetime
before the gpu process starts. gpu launches with that price as its
--max-price, so no attempt, retries included, rents dearer; and its attempts
run one after another under one deadline, so together they bill at most the
reservation.
Once the job runs, the reservation becomes the rented price times its
lifetime. When its instance is destroyed, wherever the
server sees that, the launch is billed: the rented price times the time the
instance billed. A launch that gpu reports as never created gives its
reservation back. When gpu retried a launch on another machine, each failed
attempt's bill moves out of the reservation into an entry of its own. A
ledger that cannot be read refuses launches.

An entry keeps the reservation that was checked against the cap as its
`estimate` and counts the smaller of that and any later amount, so no
settle can take a caller over the cap (as gpu's own spend ledger does).
The one exception: if gpu reports renting above the reserved price, the
most that launch can bill beyond its reservation is added as an entry of
its own, so the cap never counts less than was spent.
"""

from __future__ import annotations

import json
import math
import os
import secrets
import threading
import time
from pathlib import Path

WINDOW = 86400


class LedgerError(Exception):
    pass


class Ledger:
    def __init__(self, path: Path):
        self.path = path
        self.lock = threading.Lock()

    def _read(self) -> dict[str, list[dict]]:
        if not self.path.exists():
            return {}
        try:
            data = json.loads(self.path.read_text())
        except (OSError, json.JSONDecodeError) as exc:
            raise LedgerError(f"Spend ledger {self.path} is unreadable ({exc}); fix or remove it.") from None
        if not isinstance(data, dict):
            raise LedgerError(f"Spend ledger {self.path} is malformed; fix or remove it.")
        return data

    def _write(self, data: dict) -> None:
        self.path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
        tmp = self.path.with_suffix(".tmp")
        fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        with os.fdopen(fd, "w") as f:
            json.dump(data, f)
        os.replace(tmp, self.path)

    @staticmethod
    def _window(entries: list[dict], now: float) -> list[dict]:
        return [e for e in entries if e.get("at", 0) > now - WINDOW]

    def spent(self, caller: str) -> float:
        with self.lock:
            return sum(e["usd"] for e in self._window(self._read().get(caller, []), time.time()))

    def reserve(self, caller: str, usd: float, cap: float) -> str:
        """Reserve `usd`, or raise LedgerError naming the amounts when over `cap`."""
        if not (math.isfinite(usd) and usd >= 0 and math.isfinite(cap)):
            # A nan compares false with everything, so it would pass any cap.
            raise LedgerError(f"Refused: the spend estimate ${usd} or the daily cap ${cap} is not a number.")
        with self.lock:
            now = time.time()
            data = self._read()
            entries = self._window(data.get(caller, []), now)
            used = sum(e["usd"] for e in entries)
            if used + usd > cap + 1e-9:
                raise LedgerError(
                    f"Refused: daily spend cap for {caller} is ${cap:.2f}; "
                    f"${used:.2f} is estimated for the last 24 hours and this job could cost "
                    f"up to ${usd:.2f}. Use a cheaper max_price or a shorter expire, or wait."
                )
            key = secrets.token_hex(8)
            entries.append({"id": key, "at": now, "usd": usd, "estimate": usd})
            data[caller] = entries
            self._write(data)
            return key

    def settle(self, caller: str, key: str, usd: float | None, job_id: str | None = None,
               *, billed: bool = False) -> None:
        """Replace reservation `key` with `usd` (the final bill when `billed`), or drop it when None."""
        self._update(caller, lambda entry: entry.get("id") == key, usd, job_id, billed)

    def charge(self, caller: str, key: str, usd: float) -> None:
        """Move `usd`, the bill of a failed attempt within launch `key`, out of
        that launch's reservation into an entry of its own. The two together
        never count more than the reservation did."""
        if not (math.isfinite(usd) and usd >= 0):
            return
        with self.lock:
            now = time.time()
            data = self._read()
            entries = self._window(data.get(caller, []), now)
            for n, entry in enumerate(entries):
                if entry.get("id") == key:
                    estimate = entry.get("estimate", entry["usd"])
                    usd = min(usd, estimate)
                    left = estimate - usd
                    entries[n] = {**entry, "usd": min(entry["usd"], left), "estimate": left}
                    break
            entries.append({"id": secrets.token_hex(8), "at": now, "usd": usd, "estimate": usd,
                            "billed": usd, "launch": key})
            data[caller] = entries
            self._write(data)

    def add(self, caller: str, key: str, usd: float) -> None:
        """Count `usd` that launch `key` may bill beyond its reservation, as an
        entry of its own. Never capped: the cap must not count less than was
        spent."""
        if not (math.isfinite(usd) and usd > 0):
            return
        with self.lock:
            now = time.time()
            data = self._read()
            entries = self._window(data.get(caller, []), now)
            entries.append({"id": secrets.token_hex(8), "at": now, "usd": usd, "estimate": usd,
                            "launch": key, "over_reservation": True})
            data[caller] = entries
            self._write(data)

    def bill(self, caller: str, job_id: str, usd: float) -> None:
        """Settle the launch of `job_id` at what its destroyed instance billed."""
        self._update(caller, lambda entry: entry.get("job_id") == job_id, usd, job_id, True)

    def _update(self, caller, match, usd: float | None, job_id: str | None, billed: bool) -> None:
        if usd is not None and not (math.isfinite(usd) and usd >= 0):
            return  # an amount that is not a number leaves the entry as it was
        with self.lock:
            data = self._read()
            entries, changed = [], False
            for entry in data.get(caller, []):
                if match(entry):
                    if usd is None:
                        changed = True
                        continue
                    estimate = entry.get("estimate", entry["usd"])
                    new = {**entry, "usd": min(usd, estimate), "estimate": estimate}
                    if job_id is not None:
                        new["job_id"] = job_id
                    if billed:
                        new["billed"] = usd
                    changed = changed or new != entry
                    entry = new
                entries.append(entry)
            if changed:
                data[caller] = self._window(entries, time.time())
                self._write(data)
