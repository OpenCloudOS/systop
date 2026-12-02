#!/bin/sh
# Preserve existing configuration on upgrades (Slackware .new convention).
config() {
  NEW="$1"
  OLD="$(dirname "$NEW")/$(basename "$NEW" .new)"
  if [ ! -r "$OLD" ]; then
    mv "$NEW" "$OLD"
  elif [ "$(cat "$OLD" | md5sum)" = "$(cat "$NEW" | md5sum)" ]; then
    rm -f "$NEW"
  fi
}

config etc/systop/daemon.toml.new
config etc/logrotate.d/systop.new

mkdir -p var/log/systop var/lib/systop
chmod 0750 var/log/systop var/lib/systop

if [ -x /usr/bin/systemd-tmpfiles ]; then
  /usr/bin/systemd-tmpfiles --create systop.conf >/dev/null 2>&1 || true
fi
