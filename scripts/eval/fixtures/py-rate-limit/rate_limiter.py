from collections import deque
from typing import Deque


class SlidingWindowLimiter:
    def __init__(self, limit: int, window_secs: float):
        if limit <= 0 or window_secs <= 0:
            raise ValueError("limit and window_secs must be positive")
        self.limit = limit
        self.window_secs = window_secs
        self._timestamps: Deque[float] = deque()

    def allow(self, now: float) -> bool:
        cutoff = now - self.window_secs
        # BUG: uses `<` instead of `<=`, keeping expired entries exactly at window boundary,
        # and appends timestamp even when request is rejected.
        while self._timestamps and self._timestamps[0] < cutoff:
            self._timestamps.popleft()
        self._timestamps.append(now)
        return len(self._timestamps) <= self.limit
