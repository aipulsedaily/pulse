#!/usr/bin/env bash
# Disposable sshd rig for the holder harness: an Alpine container with a
# passwordless-sudo test user (tester), a second account (mallory) and
# key-only sshd on 127.0.0.1:2222. Used by CI; works locally with Docker.
#   rig.sh up <pubkey-file>   |   rig.sh down
set -eu
NAME=pulse-hold-rig
case "${1:-}" in
up)
    PUB="$2"
    docker rm -f "$NAME" >/dev/null 2>&1 || true
    # SYS_PTRACE: the harness inspects the (non-dumpable) holder's fd table
    # and environ as root (S6) — without it even root is denied, and an
    # inspection that cannot read must fail, not pass.
    docker run -d --name "$NAME" --cap-add SYS_PTRACE -p 127.0.0.1:2222:2222 alpine:3.20 sleep infinity >/dev/null
    docker exec "$NAME" sh -c '
        set -e
        apk add --no-cache openssh bash sudo procps python3 coreutils >/dev/null
        adduser -D -s /bin/bash tester
        sed -i "s/^tester:!/tester:*/" /etc/shadow
        adduser -D -s /bin/bash mallory
        sed -i "s#^root:x:0:0:root:/root:/bin/sh#root:x:0:0:root:/root:/bin/bash#" /etc/passwd
        echo "tester ALL=(ALL) NOPASSWD: ALL" > /etc/sudoers.d/tester
        chmod 440 /etc/sudoers.d/tester
        ssh-keygen -A >/dev/null
        mkdir -p /home/tester/.ssh'
    docker cp "$PUB" "$NAME":/home/tester/.ssh/authorized_keys
    docker exec "$NAME" sh -c 'chown -R tester:tester /home/tester/.ssh && chmod 700 /home/tester/.ssh && chmod 600 /home/tester/.ssh/authorized_keys'
    docker exec -d "$NAME" /usr/sbin/sshd -D -e -p 2222 -o PasswordAuthentication=no -o PubkeyAuthentication=yes
    for i in $(seq 1 50); do
        if (exec 3<>/dev/tcp/127.0.0.1/2222) 2>/dev/null; then echo "rig up"; exit 0; fi
        sleep 0.2
    done
    echo "rig did not come up" >&2
    exit 1
    ;;
down)
    docker rm -f "$NAME" >/dev/null 2>&1 || true
    ;;
*)
    echo "usage: rig.sh up <pubkey> | down" >&2
    exit 2
    ;;
esac
