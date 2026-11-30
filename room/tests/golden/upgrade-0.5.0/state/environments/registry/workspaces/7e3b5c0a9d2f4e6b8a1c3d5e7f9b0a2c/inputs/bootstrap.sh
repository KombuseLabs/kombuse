#!/bin/sh
set -eu
# The copy's host name, for prompts: sethostname through the image's
# hostname (the guest kernel has no /proc/sys); an image without one keeps
# the kernel's.
hostname sample-project-local 2>/dev/null || { echo sample-project-local > /proc/sys/kernel/hostname; } 2>/dev/null || echo host_name_unset >&2
# The job inputs are root-owned before any unprivileged command starts.
chmod 600 /job/host-key
mkdir -p /run/sshd /var/lib/kai /home/1000
chown 0:0 /run/sshd /var/lib/kai
chmod 755 /run/sshd
chmod 700 /var/lib/kai
chown 1000:1000 /home/1000
chmod 700 /home/1000
# Keep image accounts except the two identities managed by this bootstrap.
awk -F: '$1 != "kai" && $1 != "sshd" && $3 != 1000 && $3 != 65532' /etc/passwd > /tmp/kai-passwd
printf '%s\n' 'kai:x:1000:1000:Workspace:/home/1000:/job/login.sh' 'sshd:x:65532:65532:sshd:/run/sshd:/bin/false' >> /tmp/kai-passwd
mv /tmp/kai-passwd /etc/passwd
awk -F: '$1 != "kai" && $1 != "sshd" && $3 != 1000 && $3 != 65532' /etc/group > /tmp/kai-group
printf '%s\n' 'kai:x:1000:' 'sshd:x:65532:' >> /tmp/kai-group
mv /tmp/kai-group /etc/group
if [ -f /etc/shadow ]; then
  awk -F: '$1 != "kai" && $1 != "sshd"' /etc/shadow > /tmp/kai-shadow
else
  : > /tmp/kai-shadow
fi
printf '%s\n' 'kai:*:1:0:99999:7:::' 'sshd:!:1:0:99999:7:::' >> /tmp/kai-shadow
chmod 600 /tmp/kai-shadow
mv /tmp/kai-shadow /etc/shadow
# Server binaries are pinned and read-only; user settings stay in root home.
mkdir -p /home/1000/.vscode-server/bin
if [ ! -e /home/1000/.vscode-server/bin/a717861c07586a53d83b80d742cd3f59b20a6273 ]; then
  ln -s /opt/kai/server /home/1000/.vscode-server/bin/a717861c07586a53d83b80d742cd3f59b20a6273
fi
chown 1000:1000 /home/1000/.vscode-server /home/1000/.vscode-server/bin
mode=start
if [ ! -f /var/lib/kai/environment-6bea10a975d35f3ee4ecec010394642b3efb3c698aaf8eb3feb408c8b72c5f0e ]; then mode=first; fi
if ! /usr/bin/timeout --signal=TERM --kill-after=2 300 /usr/bin/setpriv --reuid=1000 --regid=1000 --clear-groups /bin/sh /job/setup.sh "$mode"; then
  echo setup_failed >&2
  exit 70
fi
: > /var/lib/kai/environment-6bea10a975d35f3ee4ecec010394642b3efb3c698aaf8eb3feb408c8b72c5f0e
chmod 600 /var/lib/kai/environment-6bea10a975d35f3ee4ecec010394642b3efb3c698aaf8eb3feb408c8b72c5f0e
exec /usr/sbin/sshd -D -e -f /job/sshd_config
