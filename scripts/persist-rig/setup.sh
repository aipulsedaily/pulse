#!/bin/sh
# Runs as root INSIDE the disposable Alpine rig distro (rig.ps1 runs it).
#   sh setup.sh <port> <wsl path of the tester public key> <host IPv4 DNS, comma-separated | ->
# The sshd target the persistence probes connect to:
#   - tester: key auth only, passwordless sudo (the probes' `sudo su`);
#   - pwuser: password auth (rig-pass-7731) for the in-band upload probes
#     (a host without key auth — the side lane cannot be used there);
#   - root's login shell is bash (the probes inject bash hooks into it);
#     `nohook_ash` switches it to busybox ash for its own run (R15: the
#     main Alpine case, plain `sudo su` into ash) and back;
#   - zsh: generated_scripts runs the nested reader and hooks in it, and at
#     an interactive zsh prompt through a pty (python3);
#   - mallory: a second unprivileged account (cross-user refusals).
# Never run this anywhere but a throwaway distro.
set -eu
port=$1
pub=$2
dns=${3:--}
# WSL1 may generate a resolv.conf holding only IPv6 site-local placeholders
# (fec0:0:0:ffff::N) that resolve nothing. Only then, use the host's IPv4
# resolvers (WSL1 shares the host network) and stop WSL regenerating it.
if ! grep -Eq '^nameserver [0-9]+\.' /etc/resolv.conf 2>/dev/null && [ "$dns" != "-" ]; then
    rm -f /etc/resolv.conf
    for s in $(echo "$dns" | tr ',' ' '); do echo "nameserver $s"; done > /etc/resolv.conf
    printf '[network]\ngenerateResolvConf = false\n' > /etc/wsl.conf
fi
apk update >/dev/null
apk add --no-cache openssh bash zsh dash fish sudo procps python3 coreutils >/dev/null
id tester >/dev/null 2>&1 || adduser -D -s /bin/bash tester
# An unlocked account with no password: key auth only.
sed -i 's/^tester:!/tester:*/' /etc/shadow
mkdir -p /home/tester/.ssh
cp "$pub" /home/tester/.ssh/authorized_keys
chown -R tester:tester /home/tester/.ssh
chmod 700 /home/tester/.ssh
chmod 600 /home/tester/.ssh/authorized_keys
echo 'tester ALL=(ALL) NOPASSWD: ALL' > /etc/sudoers.d/tester
chmod 440 /etc/sudoers.d/tester
id mallory >/dev/null 2>&1 || adduser -D -s /bin/bash mallory
id pwuser >/dev/null 2>&1 || adduser -D -s /bin/bash pwuser
echo 'pwuser:rig-pass-7731' | chpasswd >/dev/null
sed -i 's#^\(root:.*:\)/bin/sh$#\1/bin/bash#' /etc/passwd
ssh-keygen -A >/dev/null
cat > /etc/ssh/sshd_rig <<EOC
Port $port
ListenAddress 127.0.0.1
HostKey /etc/ssh/ssh_host_ed25519_key
PasswordAuthentication no
PubkeyAuthentication yes
AuthorizedKeysFile .ssh/authorized_keys
Subsystem sftp internal-sftp
PidFile /run/sshd_rig.pid
ClientAliveInterval 0
Match User pwuser
    PasswordAuthentication yes
    KbdInteractiveAuthentication yes
EOC
mkdir -p /run /var/empty
/usr/sbin/sshd -t -f /etc/ssh/sshd_rig
echo setup-ok
