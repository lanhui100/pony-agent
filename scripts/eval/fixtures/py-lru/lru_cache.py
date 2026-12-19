from collections import OrderedDict
from typing import Any, Optional


class LRUCache:
    def __init__(self, capacity: int):
        if capacity <= 0:
            raise ValueError("capacity must be positive")
        self.capacity = capacity
        self._store: OrderedDict[str, Any] = OrderedDict()

    def get(self, key: str) -> Optional[Any]:
        if key not in self._store:
            return None
        # BUG: forgot to mark key as most recently used
        return self._store[key]

    def put(self, key: str, value: Any) -> None:
        if key in self._store:
            self._store[key] = value
            return
        if len(self._store) >= self.capacity:
            self._store.popitem(last=False)
        self._store[key] = value
