#!/bin/sh
# A conversation in several channels (design 4.14), on one machine with two channels: a join adds,
# a name found in one channel or in several, all, name@channel, replies, the channel shown on every
# line, who, history, role, detach, and a conversation in one channel that sees nothing new.
#
#   tests/e2e/several-channels.sh [path/to/denden]
set -u
BIN=${1:-target/debug/denden}
[ -x "$BIN" ] || BIN="$BIN.exe"
T=$(mktemp -d 2>/dev/null || echo "${TMPDIR:-/tmp}/denden-e2e-$$")
mkdir -p "$T"
A="$T/laptop"
a() { DENDEN_HOME="$A" COMPUTERNAME=laptop-ak HOSTNAME=laptop-ak DENDEN_NO_BROWSER=1 "$BIN" "$@"; }
step() { printf '\n== %s\n' "$*"; }
fails=0
expect() { # expect <what> <pattern> <text>
  if printf '%s' "$3" | grep -q -- "$2"; then echo "   ok: $1"; else echo "   FAIL: $1 (wanted: $2)"; fails=$((fails + 1)); fi
}
expect_no() { # expect_no <what> <pattern> <text>
  if printf '%s' "$3" | grep -q -- "$2"; then echo "   FAIL: $1 (not wanted: $2)"; fails=$((fails + 1)); else echo "   ok: $1"; fi
}

step "two channels: vibedoc-chan (coord, back, api) and infra-chan (db, api)"
out=$(a create vibedoc-chan as coord --session aaa); echo "$out"
expect "coord attached" "This conversation is coord in vibedoc-chan" "$out"
a join vibedoc-chan as back --session bbb > /dev/null
a join vibedoc-chan as api --session ccc > /dev/null
a create infra-chan as db --session ddd > /dev/null
a join infra-chan as api --session eee > /dev/null

step "coord also joins infra-chan as ops"
out=$(a join infra-chan as ops --session aaa); echo "$out"
expect "also attached" "This conversation is also ops in infra-chan · online: " "$out"
expect "says both and how to leave one" "It is now in 2 channels: vibedoc-chan and infra-chan · to leave one: /denden:im detach <channel>" "$out"

step "status: one line per channel"
out=$(a --session aaa); echo "$out"
expect "first channel" "coord in vibedoc-chan · auto off" "$out"
expect "second channel" "ops in infra-chan · auto off" "$out"

step "a name in one channel only needs no channel"
out=$(a send back "Freeze on main at 18:00" --session aaa); echo "$out"
expect "sent, channel shown" "→ back@vibedoc-chan : Freeze on main at 18:00" "$out"
out=$(a send db "Replica lag?" --session aaa); echo "$out"
expect "found in the other one" "→ db@infra-chan : Replica lag?" "$out"

step "a name in both channels: nothing sent, the addresses are listed"
out=$(a send api "Which one?" --session aaa); code=$?; echo "$out"
expect "listed" "api is in vibedoc-chan and in infra-chan · nothing sent · say which one: api@vibedoc-chan or api@infra-chan" "$out"
expect_no "information, not an alert" "⚠" "$out"
expect "exit 1" "1" "$code"
out=$(a inbox --session ccc); expect "api of vibedoc-chan got nothing" "No new messages" "$out"
out=$(a inbox --session eee); expect "api of infra-chan got nothing" "No new messages" "$out"

step "name@channel"
out=$(a send api@infra-chan "Restart at 19:00" --session aaa); echo "$out"
expect "sent to the one named" "→ api@infra-chan : Restart at 19:00" "$out"
out=$(a inbox --session eee); echo "$out"
expect "received, unchanged for a conversation in one channel" "(( ops : Restart at 19:00 ))" "$out"
out=$(a inbox --session ccc); expect "the other api got nothing" "No new messages" "$out"

step "all needs its channel"
out=$(a send all "Hello" --session aaa); code=$?; echo "$out"
expect "refused" "all needs its channel · nothing sent · say which one: all@vibedoc-chan or all@infra-chan" "$out"
expect "exit 1" "1" "$code"
out=$(a send all@infra-chan "Maintenance tonight" --session aaa); echo "$out"
expect "sent to one channel" "→ all@infra-chan (2 denden) : Maintenance tonight" "$out"
out=$(a inbox --session bbb); echo "$out"
expect_no "vibedoc-chan did not get it" "Maintenance" "$out"

step "a list stays in one channel"
out=$(a send back,api "Sync" --session aaa); echo "$out"
expect "the channel that has both" "→ back@vibedoc-chan, api@vibedoc-chan : Sync" "$out"
out=$(a send back,db "Sync" --session aaa); code=$?; echo "$out"
expect "two channels refused" "back, db are not in one channel" "$out"
out=$(a send back@vibedoc-chan,db@infra-chan "Sync" --session aaa); code=$?; echo "$out"
expect "two channels written refused" "a message stays in one channel" "$out"
out=$(a send db,api@infra-chan "Sync infra" --session aaa); echo "$out"
expect "written once for the list" "→ db@infra-chan, api@infra-chan : Sync infra" "$out"
out=$(a send nobody "x" --session aaa); echo "$out"
expect "unknown everywhere" "no denden called nobody in vibedoc-chan or infra-chan" "$out"
out=$(a send coord "x" --session aaa); echo "$out"
expect "itself" "that is you" "$out"
out=$(a send back@other-chan "x" --session aaa); echo "$out"
expect "a channel it is not attached to" "not attached to a channel called other-chan · it is in vibedoc-chan and infra-chan" "$out"

step "what arrives shows its channel; a reply needs none"
a ask ops "Can I restart the replica?" --session ddd > /dev/null
a send coord "Main is frozen" --session bbb > /dev/null
out=$(a inbox --session aaa); echo "$out"
expect "header names both" "2 new messages for ops@infra-chan, coord@vibedoc-chan" "$out"
expect "question with its channel" "db@infra-chan · reply expected #" "$out"
expect "message with its channel" "back@vibedoc-chan : Main is frozen" "$out"
id=$(printf '%s' "$out" | sed -n 's/.*reply expected #\([0-9a-f]*\).*/\1/p' | head -1)
out=$(a reply "$id" "Yes, go ahead" --session aaa); echo "$out"
expect "reply goes where the question came from" "→ db@infra-chan · reply : Yes, go ahead" "$out"
out=$(a inbox --session ddd); echo "$out"
expect "db got the reply" "ops · reply : Yes, go ahead" "$out"

step "a listener in several channels"
a watch --session aaa --timeout 12 > "$T/watch.out" 2>&1 &
watch_pid=$!
sleep 2
a send coord "From vibedoc" --session bbb > /dev/null
a send ops "From infra" --session ddd > /dev/null
sleep 6
out=$(cat "$T/watch.out"); echo "$out"
expect "heard vibedoc-chan" "back@vibedoc-chan : From vibedoc" "$out"
expect "heard infra-chan" "db@infra-chan : From infra" "$out"
out=$(a inbox --session aaa); echo "$out"
expect "both marked read, each in its channel" "No new messages" "$out"
wait $watch_pid

step "who and history: each channel under its name"
out=$(a who --session aaa); echo "$out"
expect "who, first" "vibedoc-chan · 3 denden" "$out"
expect "who, second" "infra-chan · 3 denden" "$out"
expect "you in the second" "ops (you)" "$out"
out=$(a history --session aaa); echo "$out"
expect "history, first" "(( coord in vibedoc-chan ))\|^> coord in vibedoc-chan" "$out"
expect "history, second" "ops in infra-chan" "$out"
expect "history shows channels" "→ api@infra-chan : Restart at 19:00" "$out"
out=$(a history db --session aaa); echo "$out"
expect_no "history with one name" "back@vibedoc-chan" "$out"

step "the role is written on each denden; settings are the conversation's"
out=$(a role "release coordination" --session aaa); echo "$out"
expect "both named" "Role of coord@vibedoc-chan and ops@infra-chan: release coordination" "$out"
out=$(a who infra-chan --session aaa); echo "$out"
expect "role in infra-chan" "| ops (you) | laptop-ak · Claude | release coordination |" "$out"
out=$(a auto on --session aaa); echo "$out"
expect "auto for the conversation" "This conversation now handles requests" "$out"
a auto off --session aaa > /dev/null
out=$(a inbox --session ddd); echo "$out"
expect "the others are told" "New role for ops" "$out"

step "commands on a channel"
out=$(a invite --session aaa --no-browser); code=$?; echo "$out"
expect "invite says which" "This conversation is in vibedoc-chan and in infra-chan · nothing done · say which one: invite vibedoc-chan or invite infra-chan" "$out"
out=$(a delete api --session aaa); code=$?; echo "$out"
expect "delete says which" "api is in vibedoc-chan and in infra-chan · nothing done · say which one: delete api@vibedoc-chan or delete api@infra-chan" "$out"
out=$(a delete back --session aaa); echo "$out"
expect "delete finds the only one" "back deleted from vibedoc-chan" "$out"
out=$(a send back "x" --session aaa); echo "$out"
expect "a deleted denden does not count" "back was deleted" "$out"

step "detach: which one?"
out=$(a detach --session aaa); code=$?; echo "$out"
expect "question" "This conversation is coord in vibedoc-chan and ops in infra-chan. Which one should it leave, or both?" "$out"
expect "exit 3" "3" "$code"
out=$(a detach infra-chan --session aaa); echo "$out"
expect "one left" "no longer attached to ops@infra-chan · its messages wait" "$out"
out=$(a --session aaa); echo "$out"
expect "one channel again" "coord in vibedoc-chan" "$out"
expect_no "the other is gone" "infra-chan" "$out"

step "back in one channel: the lines of before"
out=$(a send api "Plain again" --session aaa); echo "$out"
expect "no channel shown" "(( → api : Plain again ))" "$out"
out=$(a send all "Plain all" --session aaa); echo "$out"
expect "all needs none" "→ all (1 denden) : Plain all" "$out"

step "a join or a create never leaves a channel"
a join infra-chan as ops --session aaa > /dev/null
out=$(a create third-chan as solo --session aaa); echo "$out"
expect "attached" "This conversation is also solo in third-chan" "$out"
expect "three now" "It is now in 3 channels: vibedoc-chan, infra-chan and third-chan · to leave one: /denden:im detach <channel>" "$out"
out=$(a --session aaa); echo "$out"
expect "kept the first" "coord in vibedoc-chan" "$out"
expect "kept the second" "ops in infra-chan" "$out"

step "another name in a channel it is in: the name changes there"
out=$(a join infra-chan as ops2 --session aaa); echo "$out"
expect "renamed" "This conversation is also ops2 in infra-chan" "$out"
expect "still three" "It is now in 3 channels" "$out"
out=$(a --session aaa); echo "$out"
expect_no "one denden per channel" "ops in infra-chan" "$out"

step "detach --all"
out=$(a detach --all --session aaa); echo "$out"
expect "all left" "no longer attached to coord@vibedoc-chan, ops2@infra-chan and solo@third-chan · their messages wait" "$out"
out=$(a --session aaa); echo "$out"
expect "not attached" "not attached to a denden" "$out"

step "stop the daemon"
a stop
echo
if [ "$fails" -eq 0 ]; then echo "ALL OK"; else echo "$fails FAILURE(S)"; fi
echo "(data in $T)"
exit "$fails"
