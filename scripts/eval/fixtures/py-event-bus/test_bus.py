import unittest
from bus import EventBus

class EventBusTest(unittest.TestCase):
    def test_unsubscribe_missing_is_noop(self):
        bus = EventBus()
        bus.unsubscribe('unknown', lambda x: x)
        fn = lambda x: x
        bus.subscribe('t', fn)
        bus.unsubscribe('t', fn)
        bus.unsubscribe('t', fn)

    def test_unsubscribe_during_publish(self):
        bus = EventBus()
        seen = []
        def h1(p):
            seen.append(('h1', p))
            bus.unsubscribe('t', h1)
            return 1
        def h2(p):
            seen.append(('h2', p))
            return 2
        bus.subscribe('t', h1)
        bus.subscribe('t', h2)
        res = bus.publish('t', 'go')
        self.assertEqual(res, [1, 2])
        self.assertEqual(seen, [('h1', 'go'), ('h2', 'go')])

if __name__ == '__main__':
    unittest.main()
