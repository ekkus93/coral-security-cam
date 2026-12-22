# coral-security-cam
A web based security cam for Google Coral

## Try it on the board

Everything is built on this computer; nothing is installed on the board.

    scripts/build-tflite-c.sh                                  # once
    read -rsp 'Choose a login password (10+ characters): ' PASSWORD; export PASSWORD
    LOGIN=admin scripts/run-on-board.sh 1800                   # seconds; Ctrl-C ends it

Then open https://192.168.100.2:8443 over USB. The certificate is self-signed,
so the browser warns once. Recordings and settings are deleted when the run ends.

The model goes in `build/models/`: `ssd_mobilenet_v2_coco_quant_postprocess_edgetpu.tflite`
from https://github.com/google-coral/test_data.

## Install it on the board

    scripts/install-on-board.sh                # install or update; asks for the board's sudo password
    scripts/install-on-board.sh --uninstall    # keeps settings and recordings

The camera then starts at boot, as its own user, and is reachable over USB and
Wi-Fi on port 8443. On the board:

    # you can also change your own password on the website, under Settings
    sudo coral-cam-user NAME                   # add a login or change its password
    sudo coral-cam-user --remove NAME
    journalctl -u coral-security-cam           # messages (sudo not needed for mendel)

### Opening it by name

With Avahi on the board, the website is also at `https://NAME.local:8443`, where
NAME is the board's host name (`sudo hostnamectl set-hostname NAME`, and change it
in `/etc/hosts` too). The installer opens the firewall for name lookups on Wi-Fi,
but doesn't change Avahi. If Avahi is limited to USB, set this in
`/etc/avahi/avahi-daemon.conf` and restart `avahi-daemon`:

    allow-interfaces=usb0,usb1,wlan0
    publish-aaaa-on-ipv4=no        # the website only listens on IPv4

The certificate contains the name the board had when it was made. After a rename,
delete `tls-cert.pem` and `tls-key.pem` in `/var/lib/coral-security-cam` and restart
`coral-security-cam` to get a new one.

Settings and recordings are in `/var/lib/coral-security-cam`. Video is written
only during visits, at most 500 MB in 24 hours unless changed in Settings.

At a new location, open **Set up** on the website: the camera watches the empty
room, suggests a sensitivity and areas to ignore, and lets you test them by
walking around.
