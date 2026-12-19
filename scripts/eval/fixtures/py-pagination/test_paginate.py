import unittest
from paginate import paginate


class TestPaginate(unittest.TestCase):
    def test_first_and_last_page(self):
        data = [1, 2, 3, 4, 5]
        p1 = paginate(data, page=1, page_size=2)
        self.assertEqual(p1["items"], [1, 2])
        self.assertEqual(p1["total_pages"], 3)
        self.assertTrue(p1["has_next"])

        p3 = paginate(data, page=3, page_size=2)
        self.assertEqual(p3["items"], [5])
        self.assertEqual(p3["total_pages"], 3)
        self.assertFalse(p3["has_next"])

    def test_empty_items(self):
        res = paginate([], page=1, page_size=10)
        self.assertEqual(res["items"], [])
        self.assertEqual(res["total_pages"], 0)
        self.assertFalse(res["has_next"])

    def test_exact_multiple(self):
        res = paginate([1, 2, 3, 4], page=2, page_size=2)
        self.assertEqual(res["items"], [3, 4])
        self.assertEqual(res["total_pages"], 2)
        self.assertFalse(res["has_next"])


if __name__ == "__main__":
    unittest.main()
