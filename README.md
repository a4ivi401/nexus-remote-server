# nexus-server

The self-hosted server for [Nexus Remote](https://github.com/a4ivi401/nexus-remote-client). It lets computers connect to each other by ID over the internet. A single binary runs two services:

| Service | Port | What it does |
|---|---|---|
| Rendezvous | **UDP 7700** (QUIC) | Gives each device a permanent 9-digit ID bound to its key, tracks who is online, and brokers connections. It exchanges addresses so peers can punch through NAT directly. |
| Relay | **UDP 7701** | Fallback when no direct path exists (symmetric NAT, strict firewalls). Forwards encrypted QUIC packets as-is. |

## What the server can and cannot do

The server is **untrusted by design** (see [PROTOCOL.md](https://github.com/a4ivi401/nexus-protocol/blob/master/PROTOCOL.md)).

It **cannot**:
- see screens, keystrokes or clipboard contents, since sessions are end-to-end encrypted with TLS 1.3 between the two computers;
- log in to a computer, because it never learns one-time codes;
- silently insert itself between two peers. Authentication is a PAKE bound to the TLS session, so a man-in-the-middle fails verification.

The server **never sends Wake-on-LAN** either — it isn't on your LAN. Remote wake-up goes through one of your own Nexus computers in the target's network.

It **does** see metadata: device IDs, public keys, IP addresses, who connects to whom, and relay traffic volume. It can also refuse service.

## Run

Any small Linux VPS with a public IPv4 address works.

### Installer (systemd)

```bash
curl -fsSL https://raw.githubusercontent.com/a4ivi401/nexus-remote-server/master/deploy/install.sh | sudo sh
```

It downloads the latest release (x86_64 or arm64), checks its SHA-256, installs a sandboxed systemd service and prints the **server key**. Run it again to update; the key and the IDs stay.

For a private server, pass tokens: `... | sudo NEXUS_TOKENS=my-secret sh`. They are stored in `/etc/nexus-server.env`.

### Docker

```bash
git clone https://github.com/a4ivi401/nexus-remote-server
cd nexus-remote-server
echo "NEXUS_TOKENS=my-secret" > .env      # optional: private server
docker compose up -d --build
docker compose logs nexus | grep -A2 "Server key"
```

### From source

```bash
cargo build --release
sudo install target/release/nexus-server /usr/local/bin/
sudo cp deploy/nexus-server.service /etc/systemd/system/
sudo systemctl enable --now nexus-server
journalctl -u nexus-server | grep -A2 "Server key"
```

### Firewall and check

Open **UDP 7700 and 7701** in the firewall *and* in the cloud provider's security group. Both are UDP; opening TCP does nothing.

Then test the server from your own computer with the [client](https://github.com/a4ivi401/nexus-remote-client):

```bash
nexus selftest nexus.example.com [--token my-secret]
```

It registers two temporary clients and checks the direct connection, the relay, video, input and the clipboard.

### Options (flags or environment)

| Flag | Env | Default | Meaning |
|---|---|---|---|
| `--data` | `NEXUS_DATA` | `./data` | Directory for `server.key` (keep it secret and back it up) and `devices.json` (the ID registry) |
| `--rdv-bind` | `NEXUS_RDV_BIND` | `0.0.0.0:7700` | Rendezvous bind address |
| `--relay-bind` | `NEXUS_RELAY_BIND` | `0.0.0.0:7701` | Relay bind address |
| `--relay-public` | `NEXUS_RELAY_PUBLIC` | same host as rendezvous | Relay address announced to clients, if the relay is elsewhere |
| `--tokens` | `NEXUS_TOKENS` | *(open)* | **Private mode**: comma-separated tokens. Only clients presenting one can register. |
| `--max-relay` | `NEXUS_MAX_RELAY` | `1000` | Maximum concurrent relay sessions |

If you lose `server.key`, clients that pinned it will refuse to connect until you re-pin. If you lose `devices.json`, everyone gets a new ID.

## Point clients at the server

In the app, open **Server**:

1. Enter the address, e.g. `nexus.example.com` (port 7700 is the default).
2. Optionally paste the **server key** that `nexus-server` printed at startup. If you leave it empty, the client trusts the key on the first connection and pins it from then on.
3. Click **Save & connect**. Your 9-digit ID appears.

From the CLI:

```bash
nexus server nexus.example.com --key <64-hex-key> [--token <token>]
nexus host        # prints the ID and a one-time code
```

## Develop

```bash
cargo test   # unit tests + end-to-end tests with real clients (macOS or Windows)
```

The end-to-end tests cover:
- connecting by ID directly and through the relay, with video and input flowing;
- a target that is offline;
- a wrong code over the relay;
- a host whose key changed against an address-book pin;
- private mode with and without a token;
- server key pinning and trust on first use;
- IDs that stay the same across reconnects;
- remote Wake-on-LAN by ID through a computer in the target's network, and presence tracking.

License: MIT OR Apache-2.0
