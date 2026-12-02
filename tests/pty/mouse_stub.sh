#!/bin/sh
# Plays an application that tracks the mouse (Claude Code, say): it asks for
# button reports in SGR form and writes every byte it is sent to the file "$1".
# A harness reads that file, never the screen, because an open menu covers the
# pane. The ready marker is assembled by printf, so the typed command line
# never contains it.
stty raw -echo
printf '\033[?1000h\033[?1006h'
printf 'STUB:%s\n' ready
exec cat > "$1"
