#!/bin/sh
# Skip the ADB server host and port options before recording the device command.
shift 4
printf '%s\n' "$*" >> calls
. ./behavior.sh
