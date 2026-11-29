# Prints event_sequence.py's lines with each run of consecutive network
# connects, and of disconnects, in name order, every other line in place.

function flush(i, j, t) {
  for (i = 2; i <= n; i++) {
    t = run[i]
    for (j = i - 1; j >= 1 && run[j] > t; j--) run[j + 1] = run[j]
    run[j + 1] = t
  }
  for (i = 1; i <= n; i++) print run[i]
  n = 0
  key = ""
}

{
  k = ($1 == "network" && ($2 == "[connect]" || $2 == "[disconnect]")) ? $2 : ""
  if (k == "" || k != key) flush()
  if (k != "") { key = k; run[++n] = $0 } else print
}

END { flush() }
