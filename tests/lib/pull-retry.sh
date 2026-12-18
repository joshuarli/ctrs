# Sourced by the suites. pull_retry COMMAND...: runs a pull and, when the registry refuses it
# for its rate limit, runs it again after a wait that doubles from CTRS_TEST_PULL_RETRY_SECS
# (default 5) up to 60 s, for CTRS_TEST_PULL_TRIES tries (default 6). Anonymous public.ecr.aws
# answers 429 "Rate exceeded" to a few requests a second (CTRS-253), and the qualifier's own
# pull (tests/release/qualify_release.py) waits out the same refusal. Any other failure is
# final. The output is the last try's, stdout and stderr together, and so is the status. Each
# wait is announced on file descriptor ${CTRS_TEST_PULL_NOTICE_FD:-2}, which a suite points
# away from the captured output.
pull_retry() {
  pull_wait=${CTRS_TEST_PULL_RETRY_SECS:-5}
  pull_left=${CTRS_TEST_PULL_TRIES:-6}
  while :; do
    pull_got=$("$@" 2>&1)
    pull_status=$?
    pull_left=$((pull_left - 1))
    [ "$pull_status" != 0 ] && [ "$pull_left" -gt 0 ] || break
    case $pull_got in
      *toomanyrequests* | *'Too Many Requests'* | *'Rate exceeded'* | *'limits how many pulls'* | *[!0-9a-f]429[!0-9a-f]*) ;;
      *) break ;;
    esac
    printf 'pull_retry: rate-limited; trying again in %s s (%s tries left): %s\n' "$pull_wait" "$pull_left" "$*" >&"${CTRS_TEST_PULL_NOTICE_FD:-2}"
    sleep "$pull_wait"
    pull_wait=$((pull_wait * 2))
    [ "$pull_wait" -le 60 ] || pull_wait=60
  done
  printf '%s\n' "$pull_got"
  return "$pull_status"
}
