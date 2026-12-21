#!/bin/sh
# A mail sink for `ikam watch` subscriptions (E961): sends the digest on
# stdin as one mail, titled from IKAM_WATCH_TITLE. Nothing here is a
# secret: the server, the sender, the recipient and the sign-in are read
# from the environment, which a node workload sets from an owner-only
# env_file (E946).
#
#   SMTP_URL   smtps://smtp.example.com:465 (or smtp://host:port for a test)
#   SMTP_USER  the account to sign in as (leave unset for no sign-in)
#   SMTP_PASS  its password; an app password for a mail service
#   MAIL_FROM  the sender address
#   MAIL_TO    the recipient address
set -eu
: "${SMTP_URL:?}" "${MAIL_FROM:?}" "${MAIL_TO:?}"
subject="[ikam] ${IKAM_WATCH_TITLE:-watch digest}"
msg=$(mktemp "${TMPDIR:-/tmp}/ikam-mail.XXXXXX")
trap 'rm -f "$msg"' EXIT
{
  printf 'From: %s\r\nTo: %s\r\nSubject: %s\r\n' "$MAIL_FROM" "$MAIL_TO" "$subject"
  printf 'Date: %s\r\nMIME-Version: 1.0\r\n' "$(LC_ALL=C date -u '+%a, %d %b %Y %H:%M:%S +0000')"
  printf 'Content-Type: text/plain; charset=utf-8\r\nX-Ikam-Watch: digest\r\n\r\n'
  cat
  printf '\r\n'
} > "$msg"
set -- --silent --show-error --fail --max-time 25 --url "$SMTP_URL" \
  --mail-from "$MAIL_FROM" --mail-rcpt "$MAIL_TO" --upload-file "$msg"
case "$SMTP_URL" in smtps://*) set -- "$@" --ssl-reqd ;; esac
if [ -n "${SMTP_USER:-}" ]; then
  # Read the sign-in from a file curl alone reads, so it never shows in ps.
  cfg=$(mktemp "${TMPDIR:-/tmp}/ikam-curl.XXXXXX")
  trap 'rm -f "$msg" "$cfg"' EXIT
  chmod 600 "$cfg"
  printf 'user = "%s:%s"\n' "$SMTP_USER" "${SMTP_PASS:?}" > "$cfg"
  set -- "$@" --config "$cfg"
fi
# Not exec: the EXIT trap must run to remove the files, the sign-in among them.
curl "$@"
