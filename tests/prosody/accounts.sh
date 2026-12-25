#!/bin/bash
# Test accounts, (re)registered on every start. Password: "test".
set -e
# A fresh volume belongs to root; Prosody runs as its own user.
chown prosody:prosody /var/lib/prosody
# Keep u81–u86 for TUI and u87–u88 for archive fault injection. Sharing a
# mailbox with another suite can leave an offline stanza for its next login.
for user in admin alice bob carol dave erin frank nickui $(seq -f "u%02g" 1 88); do
	prosodyctl register "$user" localhost test
done
exec /entrypoint.sh prosody
