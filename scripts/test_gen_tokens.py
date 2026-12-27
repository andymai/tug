import importlib.util
import json
import unittest
from pathlib import Path

SPEC = importlib.util.spec_from_file_location("gen_tokens", Path(__file__).with_name("gen-tokens.py"))
gen = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(gen)


class GenTokens(unittest.TestCase):
    def test_every_spacing_token_reaches_the_utilities(self):
        tokens = json.loads(gen.SOURCE.read_text())
        theme = gen.render(tokens).partition("@theme inline {")[2].partition("\n}")[0]
        for token in tokens["spacing"]["tokens"]:
            name = token["name"]
            self.assertIn(f"  --spacing-{name.removeprefix('space-')}: var(--{name});", theme.splitlines())


if __name__ == "__main__":
    unittest.main()
