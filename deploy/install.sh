#!/bin/sh
# Install or update nexus-server on a systemd Linux machine (x86_64 or arm64):
#   curl -fsSL https://raw.githubusercontent.com/a4ivi401/nexus-remote-server/master/deploy/install.sh | sudo sh
# Options (environment): NEXUS_VERSION=v0.4.0   NEXUS_TOKENS=secret1,secret2
# Remove: sudo systemctl disable --now nexus-server, then delete
#   /usr/local/bin/nexus-server /etc/systemd/system/nexus-server.service
#   /etc/nexus-server.env /var/lib/private/nexus-server (server key and IDs!)
set -eu

main() {
  repo=a4ivi401/nexus-remote-server
  [ "$(id -u)" = 0 ] || die "run as root (sudo)"
  [ "$(uname -s)" = Linux ] || die "Linux only"
  command -v systemctl >/dev/null || die "systemd not found; use Docker (see README)"
  command -v curl >/dev/null || die "curl not found"
  case "$(uname -m)" in
    x86_64 | amd64) arch=x86_64 ;;
    aarch64 | arm64) arch=aarch64 ;;
    *) die "unsupported CPU $(uname -m)" ;;
  esac
  if [ -n "${NEXUS_VERSION:-}" ]; then
    base="https://github.com/$repo/releases/download/$NEXUS_VERSION"
  else
    base="https://github.com/$repo/releases/latest/download"
  fi

  tmp=$(mktemp -d)
  trap 'rm -rf "$tmp"' EXIT
  file="nexus-server-linux-$arch.tar.gz"
  echo "Downloading $file ..."
  curl -fsSL "$base/$file" -o "$tmp/$file"
  curl -fsSL "$base/SHA256SUMS" -o "$tmp/SHA256SUMS"
  (cd "$tmp" && grep " $file\$" SHA256SUMS | sha256sum -c -) || die "checksum mismatch"
  tar -xzf "$tmp/$file" -C "$tmp"
  "$tmp/nexus-server" --version

  install -m 755 "$tmp/nexus-server" /usr/local/bin/nexus-server
  install -m 644 "$tmp/nexus-server.service" /etc/systemd/system/nexus-server.service
  if [ -n "${NEXUS_TOKENS:-}" ]; then
    (umask 077 && printf 'NEXUS_TOKENS=%s\n' "$NEXUS_TOKENS" >/etc/nexus-server.env)
  fi
  systemctl daemon-reload
  systemctl enable -q nexus-server
  systemctl restart nexus-server
  sleep 2
  systemctl is-active -q nexus-server || {
    journalctl -u nexus-server -n 20 --no-pager
    die "the service did not start"
  }

  echo
  echo "nexus-server is running."
  echo "  Server key: $(cat /var/lib/nexus-server/server.pub)"
  echo "  Open UDP ports 7700 and 7701 in the firewall (and at your hosting provider)."
  if command -v ufw >/dev/null && ufw status | grep -q "Status: active"; then
    echo "    here: sudo ufw allow 7700:7701/udp"
  fi
  echo "  Then test from your computer: nexus selftest <this server's address>"
}

die() {
  echo "error: $*" >&2
  exit 1
}

main
