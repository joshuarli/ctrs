#!/usr/bin/env python3
"""Another program's TCP listener, for clash checks: listens on ADDRESS:PORT
with SO_REUSEADDR, as servers usually do, until killed or 60 s pass.

Usage: tests/lib/stand_in_listener.py ADDRESS PORT
"""
import socket
import sys
import time

family = socket.AF_INET6 if ':' in sys.argv[1] else socket.AF_INET
with socket.socket(family) as s:
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    s.bind((sys.argv[1], int(sys.argv[2])))
    s.listen()
    time.sleep(60)
