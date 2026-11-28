#!/bin/sh
set -eu
mkdir -p /usr/local/share
printf '%s\n' "$GREETING" > /usr/local/share/qualify-feature-marker
