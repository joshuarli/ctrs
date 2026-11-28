import runner

runner.CTRS_BIN = runner.REPO / '.work/wt/mac-layer-release/target/release/ctrs'
assert runner.sha256_file(runner.CTRS_BIN) == '10667e6d929207167f1812e5fd41c7ad6474f12bc9d5a42788af5ae027c93d17'
runner.RATE_LOAD_PY = runner.REPO / ".work/tmp/w2-rate-c16/affinity_client.py"
raise SystemExit(runner.main())
