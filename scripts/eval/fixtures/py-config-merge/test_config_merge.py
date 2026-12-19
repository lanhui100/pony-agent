import unittest
from config_merge import merge_config


class TestConfigMerge(unittest.TestCase):
    def test_nested_merge_does_not_mutate_defaults(self):
        defaults = {
            "server": {"host": "127.0.0.1", "port": 8080, "tls": {"enabled": False}},
            "tags": ["base"],
        }
        overrides = {
            "server": {"port": 9090, "tls": {"enabled": True, "cert": "a.pem"}},
        }
        result = merge_config(defaults, overrides)
        self.assertEqual(result["server"]["host"], "127.0.0.1")
        self.assertEqual(result["server"]["port"], 9090)
        self.assertEqual(result["server"]["tls"], {"enabled": True, "cert": "a.pem"})
        # defaults must remain untouched
        self.assertEqual(defaults["server"]["port"], 8080)
        self.assertEqual(defaults["server"]["tls"], {"enabled": False})


if __name__ == "__main__":
    unittest.main()
