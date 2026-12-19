import unittest
from rate_limiter import SlidingWindowLimiter


class TestSlidingWindowLimiter(unittest.TestCase):
    def test_rejected_requests_do_not_consume_quota_and_boundary_expires(self):
        lim = SlidingWindowLimiter(limit=2, window_secs=10.0)
        self.assertTrue(lim.allow(0.0))
        self.assertTrue(lim.allow(5.0))
        self.assertFalse(lim.allow(6.0))
        self.assertFalse(lim.allow(7.0))
        # At t=10.0, t=0.0 has expired (10.0 - 0.0 >= 10.0), so 1 slot is free
        self.assertTrue(lim.allow(10.0))
        self.assertFalse(lim.allow(11.0))


if __name__ == "__main__":
    unittest.main()
