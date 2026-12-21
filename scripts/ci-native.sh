#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
# The Unicode case-fold table must equal what its generator writes on Python 3.14.
set -euo pipefail
cd "$(dirname "$0")/.."
python tools/unicode/generate.py
git diff --exit-code -- backend/src/py/unicode_tables.rs
