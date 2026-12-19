import unittest
from models import LineItem
from pricing import compute_total_cents

class PricingTest(unittest.TestCase):
    def test_multi_qty_and_discount(self):
        items = [LineItem('A', 1000, 2), LineItem('B', 500, 3)]
        self.assertEqual(compute_total_cents(items, 0), 3500)
        self.assertEqual(compute_total_cents(items, 10), 3150)

if __name__ == '__main__':
    unittest.main()
