class EventBus:
    def __init__(self):
        self._handlers = {}

    def subscribe(self, topic: str, fn):
        self._handlers.setdefault(topic, []).append(fn)

    def unsubscribe(self, topic: str, fn):
        # BUG: raises KeyError / ValueError instead of no-op on missing handler
        self._handlers[topic].remove(fn)

    def publish(self, topic: str, payload):
        # BUG: mutating handlers during publish skips items & fails if exception not isolated
        results = []
        for fn in self._handlers.get(topic, []):
            results.append(fn(payload))
        return results
