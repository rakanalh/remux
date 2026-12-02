#!/bin/sh
# Appends the pane's size, as `stty size` prints it, to the file "$1": once at
# start and again whenever it changes. Each line is a DISTINCT size, not a
# signal: two resizes that end on the size already written add nothing, and a
# harness that counts lines counts size changes the program saw. The trap catches each SIGWINCH as it
# comes; the loop re-reads the size every 0.2 s as well, because a shell can
# drop a SIGWINCH that arrives while it runs the trap for the previous one,
# and the final size must still land in the file.
f=$1
last=
report() {
    s=$(stty size)
    if [ "$s" != "$last" ]; then
        printf '%s\n' "$s" >> "$f"
        last=$s
    fi
}
trap report WINCH
report
while :; do
    sleep 0.2 &
    wait $!
    report
done
