#!/usr/bin/env python3
"""Receive a Nyx machine's serial log over the LAN (the kernel's `netlog`, netconsole-style).

On the Nyx machine (Terminal):   netlog <this PC's IP>        (or: netlog broadcast)
On this PC:                      python tools/netlog.py [--port 6666] [--out FILE]

Prints everything as it arrives and appends it to a log file (default: netlog-<date>.log in the
current directory). Windows will ask once whether Python may receive on private networks: allow it.
The Nyx side remembers the target across reboots, so leave this running and power-cycle freely.
"""
import argparse
import datetime
import socket
import sys


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--port", type=int, default=6666)
    ap.add_argument("--out", default=f"netlog-{datetime.date.today():%Y%m%d}.log")
    args = ap.parse_args()

    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    sock.bind(("0.0.0.0", args.port))

    # Which address to give the Nyx machine: the one this PC uses to reach the LAN.
    try:
        probe = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        probe.connect(("192.0.2.1", 9))  # no packet is sent; this just picks the outgoing interface
        mine = probe.getsockname()[0]
        probe.close()
    except OSError:
        mine = "<this PC's IP>"
    print(f"netlog: listening on UDP {args.port}, saving to {args.out}")
    print(f"netlog: on the Nyx machine, run:  netlog {mine}" + ("" if args.port == 6666 else f":{args.port}"))
    sys.stdout.flush()

    last_from = None
    with open(args.out, "ab") as log:
        while True:
            data, (host, _) = sock.recvfrom(65535)
            if host != last_from:
                banner = f"\n----- from {host} at {datetime.datetime.now():%H:%M:%S} -----\n".encode()
                sys.stdout.buffer.write(banner)
                log.write(banner)
                last_from = host
            sys.stdout.buffer.write(data)
            sys.stdout.flush()
            log.write(data)
            log.flush()


if __name__ == "__main__":
    try:
        sys.exit(main())
    except KeyboardInterrupt:
        sys.exit(0)
