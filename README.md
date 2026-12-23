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
    sudo coral-cam-user --remove NAME          # the last login can't be removed
    journalctl -u coral-security-cam           # messages (sudo not needed for mendel)

Without internet, starting takes two minutes longer, because the camera first
waits for the clock to be set. The installer waits for that too.

After an update, reload open tabs of the website; saving settings from an old
page is refused. Emails still waiting from a version before December 22, 2026 are
dropped, as they don't say whom they were for.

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

## How it works

At a new location, open **Set up** on the website: the camera watches the empty
room, suggests a sensitivity and areas to ignore, and lets you test them by
walking around.

### Visits and clips

A visit starts when someone is seen and ends when nobody has been seen for a
while (30 seconds unless changed). Its clip starts 3 seconds earlier, pauses while
nobody is in view, and never gets longer than the limit in Settings.

Nothing is saved or emailed from times when recording is switched off, outside
the recording hours or paused by the guided setup. The live view goes on. A visit
ends when such a pause begins, and afterwards someone has to be seen again to
start a new one. Recording hours are in the time zone shown next to them,
wherever the browser is.

The Watch page shows "Recording" only while video is being saved, and otherwise
why it isn't.

### When the camera can't see

If the picture shows next to nothing for 10 seconds, the website says that the camera
is covered or the room is too dark, instead of calling the room empty. After 5 minutes
an email says so too, unless that is switched off in the email settings. Only time when
visits would be recorded counts. There is one email each time this happens, and at most
one per "Wait between alerts". A waiting one is kept in memory only: after a restart the
5 minutes begin again.

This isn't noticed if only part of the lens is covered, the picture is blurred but
still shows large shapes, or the camera has been turned to look at something else. A
plain wall that fills the picture counts as covered.

### Storage

To spare the flash storage, video is only written during visits, at most 500 MB
in 24 hours unless changed in Settings. Deleting clips doesn't make room for more:
what counts is what was written. After that, visits get a picture but no clip.
When updating from a version that didn't keep count, clips that were deleted
before can't be included.

The oldest visits are deleted when they need more than the space set for them,
or when less than 300 MB would stay free on the disk. If that isn't enough, or the
free space can't be measured, the clip ends early and the next visit tries again.
Unknown free space never causes visits to be deleted.

The camera also starts when its disk is completely full: the live view works, and
the Watch page says that the storage can't be used. While nothing can be stored,
visits aren't kept and don't send alerts. It checks every half minute whether
writing works again, and then goes on by itself.

### Email alerts

Alerts are sent through Gmail, which needs an app password
(https://myaccount.google.com/apppasswords, only with 2-Step Verification). It is
stored unencrypted on the board, so a separate Gmail account is safer.

Without a connection, emails wait for up to two days. A waiting email is cancelled
for good if the sender or recipients change, alerts or that kind of alert are
switched off, or its visit is deleted. Correcting the app password keeps it.
If one of its emails is just being sent, the change or deletion waits until that is
over: usually a few seconds, but longer on a bad connection. That email may still
arrive, but nothing is sent after the change is confirmed.

A finished clip is only sent once it is safely stored and all of it has been checked.
The first 30 seconds of a longer visit are sent while it goes on. If the camera stopped before that,
the next start repairs and sends it, up to two days after the visit began. After
Gmail has taken an email, the camera notes that on its disk, and tries until it
works. If the camera loses power, or stops, before then, that email may come twice.
An alert that can't be stored is kept in memory and tried again every 20 seconds.
An email isn't sent at all while that can't be noted, as on a read-only disk. If its
visit can't be read for a while, or doesn't fit the email, it is tried again for two
days. Pictures and clips are only sent if they are the visit's own files, not links.
A test email isn't sent while it is uncertain whether the settings were saved.

If the settings were changed in another tab meanwhile, saving is refused, so that
an old page can't bring back a recipient who was removed.

### When saving is uncertain

Sometimes a disk takes a change, but can't promise that it survives a power cut. The
website says so, and the change is in effect. Until the camera has saved it for good,
which it tries every minute, uncertain settings stop recording, uncertain email
settings stop emails, and a password can't be changed again.

## If something goes wrong

Settings, logins and recordings are in `/var/lib/coral-security-cam`; the messages
of `journalctl -u coral-security-cam` tell what is wrong.

- **A clip was cut off by a power cut:** the next start repairs it, while the
  live view already works. The last seconds are lost, up to about half a minute.
- **A clip stays at "saving the clip":** it couldn't be written or checked, so it
  can't be watched, sent or deleted yet. The camera tries again every minute. A
  repair writes a copy of the clip, which needs room on the disk and within the
  daily limit; until there is, the clip stays as it is.
- **A clip has disappeared, but its visit is there:** nothing in the file can be
  played. It is kept as `visits/NUMBER/clip.mp4` until the visit is deleted.
- **A visit is missing after a start:** its files couldn't be read. Nothing of it is
  deleted, and the camera tries again every minute.
- **A visit can't be opened or deleted, and the messages say that something was
  replaced:** its directory or a file in it isn't the one the camera had before, as
  after restoring a backup while it runs. It leaves both alone. Put the right one
  back. If the new one is right, restart the camera. A picture that was replaced is
  kept until its visit is deleted.
- **Video has gaps, or stops because of the storage, and goes on later:** the disk
  or the processor couldn't keep up. The camera keeps about a minute of video in
  memory for a slow disk and leaves out the rest; the messages tell how much. The
  live view goes on.
- **Nothing is recorded, and the messages say "can't tell how much was recorded":**
  `visits/usage.log` is gone and an old clip can't be read. Make it readable, or wait
  a day.
- **The messages say that `next-id` and `next-id-2` are missing:** visits go on, with
  numbers from a random place. It is very unlikely, but not impossible, that an old
  link then leads to a new visit. Only a backup of one of the files rules that out.
- **No visits are recorded, and the messages mention `next-id`:** both files with the
  next visit number are damaged. Restore one of them from a backup. If you have none,
  delete both `visits/next-id` and `visits/next-id-2`; numbers then start at a random
  place.
- **All passwords are forgotten:** `sudo coral-cam-user NAME` sets a new one.
- **"users.json is damaged":** the camera doesn't start and leaves the file alone.
  Move it away, then create a login again:

      sudo mv /var/lib/coral-security-cam/users.json ~/users.json.damaged
      sudo coral-cam-user NAME
      sudo systemctl start coral-security-cam    # in case it had given up

## Known limits

- Damage inside the picture data of a clip isn't noticed, only damage to its
  structure and to the start of each picture. Such a clip may show errors while it
  plays. If several lengths in the last two seconds are damaged so that they still
  agree, that looks like a power cut, and the repair drops those seconds.
- Another recording that is copied over a visit's file by hand can't be recognized.
- If the disk fails, alerts that couldn't be stored are lost when the camera stops.
- After a power cut, the count of written video can be too low by the last two
  seconds or so of video.
- An email can come twice in the case described under "Email alerts".
- A visit number could only come twice if an old backup of the `visits` directory is
  restored, or both files with the next number are lost.
- Going back to an older version needs a backup of its `visits/usage.log`, as it can't
  read the new one, and would count too little for a day.
- Going back to a version from before visits had their own numbers shows wrong times
  for newer visits.

## Checks

    (cd web && npm ci && npm run build)        # first, as the program contains the website
    cargo test --locked
    cargo clippy --locked --all-targets
    (cd web && npm test)
    python3 tools/test_score_models.py
    python3 tools/test_full_disk_guard.py
    scripts/test-full-disk.sh                  # on a small file system in memory
