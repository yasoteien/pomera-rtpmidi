# pomera-rtpmidi

Turns a Pomera DM250 running Debian into a network MIDI (RTP-MIDI) receiver. It takes a performance from an iPhone, iPad or Mac over Wi-Fi and plays it on the MIDI instruments connected to the Pomera by USB.

- It is meant for use at home. Turn it off before you take the Pomera outside; moving to another Wi-Fi while it sleeps has not been tested.
- It is off by default. No port is open until you run `pomera-rtpmidi on`.
- It works only on the network where you turned it on. On any other network it stops by itself.
- Every USB MIDI output appears as a destination. There is no configuration file.

```
sudo apt update
sudo apt install pomera-rtpmidi
pomera-rtpmidi on       # start receiving on the current network
pomera-rtpmidi status   # show the state and the destinations
pomera-rtpmidi off      # stop, close all ports, forget the allowed networks
```

Newer versions of [pomera-dm250-image](https://github.com/yasoteien/pomera-dm250-image) (Debian 13) include it, so the two `apt` lines are not needed there. In older versions the apt repository is already set up.

At the Pomera itself, `on` and `off` need no password; over ssh they need sudo. `--plain` prints the state for other programs.

RTP-MIDI has neither encryption nor passwords. Use it only on your home network and turn it off when you do not need it. The receiver accepts packets from its own subnet only, but anyone on that network can connect.

It uses two UDP ports per MIDI output, starting at 5004, and UDP 5353 for Bonjour (mDNS). It receives only, supports IPv4 only, and does not support software synthesizers.

See the [terms of use](TERMS.md) (in Japanese). In short: this is a personal project, provided as is, without support. License: [MIT](LICENSE).
