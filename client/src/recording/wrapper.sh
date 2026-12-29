umask 077
mkdir @dir || exit 1
child=
publish_completion() {
    printf '%s\n' "$1" > @dir/done.tmp && mv @dir/done.tmp @dir/done
}
cleanup() {
    trap '' HUP INT TERM
    if [ -z "$child" ]; then child=$!; fi
    if [ -n "$child" ]; then
        printf '@token %s\n' "$child" > @dir/owner
        pid=$child
        if ( @live ); then kill -INT "$child" 2>/dev/null; fi
        wait "$child"
        publish_completion "$?"
    fi
}
trap 'cleanup; exit' HUP INT TERM
@command > @dir/log 2>&1 &
child=$!
printf '@token %s\n' "$child" > @dir/owner
printf '@token %s\n' "$child"
wait "$child"
code=$?
publish_completion "$code"
cat @dir/log >&2
exit "$code"
