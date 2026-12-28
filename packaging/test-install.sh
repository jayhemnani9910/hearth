#!/bin/sh
# Installs a built package with apt in a clean Ubuntu 26.04 container and uses
# it there: over a real ssh connection, and next to a second account that must
# not get in. Needs docker and the network.
#   packaging/test-install.sh dist/hearth_X_amd64.deb
set -eu
deb=${1:?usage: test-install.sh DEB}
exec docker run --rm -i -v "$(realpath "$deb"):/hearth.deb:ro" ubuntu:26.04 bash -s <<'IN'
set -u
fail=0
check() {
    printf '%-62s' "$1"
    shift
    if "$@" >/tmp/out 2>&1; then echo ok; else echo FAIL; sed 's/^/    /' /tmp/out | tail -20; fail=1; fi
}
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq >/dev/null 2>&1
cp /hearth.deb /tmp/hearth.deb
check "apt installs the package with its dependencies" apt-get install -y -qq --no-install-recommends /tmp/hearth.deb
check "the installed programs start" sh -c "hearth version && hearthd --version && hearth-app --version"
apt-get install -y -qq --no-install-recommends openssh-server >/dev/null 2>&1
useradd -m -s /bin/bash alice
useradd -m -s /bin/bash bob
mkdir -p /run/sshd /home/alice/.ssh
ssh-keygen -q -t ed25519 -N '' -f /home/alice/.ssh/id_ed25519
cp /home/alice/.ssh/id_ed25519.pub /home/alice/.ssh/authorized_keys
printf 'Host *\n  StrictHostKeyChecking accept-new\n' >/home/alice/.ssh/config
chown -R alice: /home/alice/.ssh
chmod 700 /home/alice/.ssh
chmod 600 /home/alice/.ssh/*
$(command -v sshd)
as() { u=$1; shift; runuser -u "$u" -- env -i HOME="/home/$u" USER="$u" PATH=/usr/bin:/bin TERM=xterm-256color SHELL=/bin/bash "$@"; }

# Over ssh. No server runs yet: the far side starts it.
box=ssh:alice@localhost
check "a session over ssh, with no server running there" as alice hearth --host $box new -n far -- sh -c 'echo over-ssh; exec sleep 600'
b=$(as alice hearth --host $box --json ls | sed -n 's/.*"block": *"\(b[0-9]*\)".*/\1/p' | head -1)
check "output is there" as alice hearth --host $box wait -t "$b" --text over-ssh --timeout 5000
check "the same server is reached without ssh" sh -c "runuser -u alice -- env -i HOME=/home/alice PATH=/usr/bin hearth ls | grep -q far"
as alice sh -c "mkfifo ~/keys; exec 3<>~/keys; hearth --host $box attach -t $b <&3; echo exit-\$?" >/tmp/attach 2>&1 &
sleep 2
check "attach over ssh shows the terminal" grep -q over-ssh /tmp/attach
pkill -f 'sshd-session: alice|sshd: alice' ; sleep 2
check "attach ends with 7 when ssh is cut" grep -q exit-7 /tmp/attach
check "the program is still running" as alice hearth info -t "$b"
check "a wrong ssh account says why" sh -c "runuser -u alice -- env -i HOME=/home/alice PATH=/usr/bin hearth --host ssh:nobody-here@localhost ls 2>&1 | grep -qi 'permission denied'"

# Another account on the same computer.
sock=$(as alice hearth server status | sed -n 's/^socket //p')
check "another account cannot use the socket ($sock)" sh -c "! runuser -u bob -- env -i HOME=/home/bob PATH=/usr/bin hearth --host unix:$sock ls"
mkdir -p /home/alice/.config/hearth
printf '#!/bin/sh\necho "{\\"UserProfile\\":{\\"LoginName\\":\\"alice@example.com\\"}}"\n' >/home/alice/whois
chmod 755 /home/alice /home/alice/whois
echo 'hearth.set{ listen = { "tcp:127.0.0.1:7701" }, allow = { "alice@example.com" }, whois = "/home/alice/whois" }' >/home/alice/.config/hearth/config.lua
chown -R alice: /home/alice/.config
as alice hearth config reload >/dev/null; sleep 1
check "the TCP listener lets its owner in" as alice hearth --host tcp:127.0.0.1:7701 ls
as bob hearth --host tcp:127.0.0.1:7701 ls >/tmp/bob 2>&1; echo "exit $?" >>/tmp/bob
check "and refuses another account, although whois says alice" sh -c "grep -q 'another local account' /tmp/bob && grep -q 'exit 6' /tmp/bob || { cat /tmp/bob; false; }"

check "the server stops" as alice hearth server stop --force
check "apt removes the package" apt-get remove -y -qq hearth
check "nothing is left in /usr" sh -c "! ls /usr/bin/hearth* /usr/lib/systemd/user/hearth.service 2>/dev/null | grep ."
exit $fail
IN
