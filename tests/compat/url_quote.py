"""Prints its argument percent-encoded for a URL's query, every reserved character escaped.

Usage: url_quote.py TEXT
"""

import sys
import urllib.parse

if len(sys.argv) != 2:
    raise SystemExit("usage: url_quote.py TEXT")
print(urllib.parse.quote(sys.argv[1], safe=""))
