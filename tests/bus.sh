#!/bin/bash
# Sends the bus hook messages from the phone and from a local session, and
# checks that a phone "!" line runs only when it is an open move, that the
# hook runs it and hands over its output, closes its item, and that a Stop
# leaves it waiting.
#   tests/bus.sh     prints "all cases right" or each wrong one
H=$(cd "$(dirname "$0")/.." && pwd)/hooks/fleet-bus
T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT
export HOME=$T
S=33333333-3333-4333-8333-333333333333
mkdir -p "$HOME/.fleet/open" "$HOME/.fleet/bus/$S" "$HOME/.fleet/relay/$S"
printf '#!/bin/sh\necho pages up in "$PWD"\n' > "$T/ok.sh"
printf '#!/bin/sh\ntouch "%s/ran"\n' "$T" > "$T/bad.sh"
chmod +x "$T/ok.sh" "$T/bad.sh"
printf '3\tp\t\n1\t3\t1700000000\t`! %s/ok.sh` uploads the pages.\n' "$T" > "$HOME/.fleet/open/$S"

wrong=0
hook() {  # event: what the hook prints for that event
    printf '{"session_id":"%s","hook_event_name":"%s","cwd":"%s","transcript_path":"%s/t.jsonl"}' "$S" "$1" "$T" "$T" | "$H"
}
# case: where the message comes from, its text, and a word the answer must hold
check() {
    printf '%s\n' "$2" > "$HOME/.fleet/$1/$S/m"
    out=$(hook UserPromptSubmit)
    case $out in
        *"$3"*) ;;
        *) echo "wrong: $1 '$2' gave: $out"; wrong=1 ;;
    esac
}
check relay "! $T/ok.sh" "pages up in $T"
# running an item's command closes that item, through the phone's drop folder
D="$HOME/.fleet/relay/.drop/$S.1"
[[ -e $D && $(<"$D") == *"uploads the pages"* ]] || { echo "wrong: no drop file for item 1"; wrong=1; }
check relay "! $T/ok.sh" 'write \"Closed: 1\"'
check relay "!  $T/ok.sh " 'exit 0'
check relay $'1 yes\n! '"$T/ok.sh" '- The user ran this from the phone'
check relay "! $T/bad.sh" 'REFUSED'
[ -e "$T/ran" ] && { echo "wrong: a refused command ran"; wrong=1; }
check relay '! rm -rf ~' 'REFUSED'
check relay $'1 yes\n! /tmp/other.sh' 'REFUSED'
check relay '1 yes' '- 1 yes'
check bus '! anything' '- ! anything'
# a turn that ends leaves a phone command for the prompt fleet types
printf '! %s/ok.sh\n' "$T" > "$HOME/.fleet/relay/$S/m"
out=$(hook Stop)
[ -z "$out" ] && [ -e "$HOME/.fleet/relay/$S/m" ] || { echo "wrong: Stop gave: $out"; wrong=1; }
out=$(hook UserPromptSubmit)
[[ $out == *"pages up"* ]] || { echo "wrong: the prompt after Stop gave: $out"; wrong=1; }
# a turn that ends with a message leaves a mark, so fleet keeps the answer before
printf 'hello\n' > "$HOME/.fleet/bus/$S/m"
out=$(hook Stop)
[[ $out == *"hello"* ]] && [ -e "$HOME/.fleet/keep/$S" ] || { echo "wrong: Stop with a message gave: $out"; wrong=1; }
rm "$HOME/.fleet/open/$S"
check relay "! $T/ok.sh" 'REFUSED'
# a prompt that answers the item ("3 done") may empty the list first; the
# move in the session's last answer still lets the command run
said() { printf '{"type":"user"}\n{"type":"assistant","message":{"content":[{"type":"text","text":"%s"}]}}\n' "$1" > "$T/t.jsonl"; }
said "Done.\\n\\n3. Your move: \`! $T/ok.sh\` uploads."
check relay "! $T/ok.sh" "pages up in $T"
said "\`! $T/bad.sh\` is not a move."
check relay "! $T/bad.sh" 'REFUSED'
# A sync tool's hidden temp file is not a message: taking one made the
# message come twice (Syncthing, 11 Dec 2026). ferry's is .ferry-tmp-<tag>.
printf 'twice\n' > "$HOME/.fleet/relay/$S/.ferry-tmp-m"
out=$(hook UserPromptSubmit)
[[ $out != *twice* ]] && [ -e "$HOME/.fleet/relay/$S/.ferry-tmp-m" ] || { echo "wrong: a temp file was taken: $out"; wrong=1; }
# A folder named by the tag in another case is read too: the phone wrote
# relay/brix for the session tagged "Brix" (1 Jan 2027).
mkdir -p "$HOME/.cc-sessions" "$HOME/.fleet/relay/brix"
printf '{"sessions":{"%s":{"tags":["Brix"]}}}' "$S" > "$HOME/.cc-sessions/bookmarks.json"
printf 'lower case\n' > "$HOME/.fleet/relay/brix/m"
out=$(hook UserPromptSubmit)
[[ $out == *"lower case"* ]] && [ ! -e "$HOME/.fleet/relay/brix/m" ] || { echo "wrong: relay/brix was not read: $out"; wrong=1; }
[ $wrong = 0 ] && echo "all cases right"
exit $wrong
