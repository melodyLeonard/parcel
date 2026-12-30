# <img src="src-tauri/icons/64x64.png" alt="" width="36"> Parcel

Send files and folders between devices. Open Parcel on both devices, choose the recipient and accept on the other end.

**Android 7.0+** · [Download APK](https://github.com/melodyLeonard/parcel/releases/download/android-v1.0.0/Parcel-1.0.0-Android.apk) · [Checksum](https://github.com/melodyLeonard/parcel/releases/download/android-v1.0.0/Parcel-1.0.0-Android.apk.sha256)

**Windows x64** · [Installer](https://github.com/melodyLeonard/parcel/releases/download/v1.0.0/Parcel-1.0.0-Windows-x64-Setup.exe) · [Portable app](https://github.com/melodyLeonard/parcel/releases/download/v1.0.0/Parcel-1.0.0-Windows-x64.exe) · [Checksums](https://github.com/melodyLeonard/parcel/releases/tag/v1.0.0)

Both Windows downloads are unsigned. Windows may show a SmartScreen warning.

![Send from your Mac](docs/screens/01-devices.webp)

① Copy this Mac’s invite. ② Add a device. ③ Click a device or drop a file or folder on it. ④ Choose a file first. ⑤ Choose a folder first.

For a group, choose the file or folder first, select up to four devices, then press the arrow. For transfers of at least 8 MiB, compatible recipients can exchange verified pieces while downloading. Each person can pause or decline independently.

## Visual guide

The examples use sample files, devices, speeds and a nonfunctional QR code.

<details>
<summary>Find, pair or rename a device</summary>

![Discovery on a phone](docs/screens/02-discovery.webp)

① Open Parcel on both devices. ② If discovery is unavailable, allow local network access or add an invite.

![Pair or rename a device](docs/screens/03-invites.webp)

Tap **+** to ① show your code, ② scan, ③ choose from Photos, ④ import a QR image, ⑤ copy your invite or ⑥ forget a saved device.

To rename this device in Parcel, ⑦ tap the pencil, ⑧ enter a name or restore the default, then ⑨ save.

![Confirm a device](docs/screens/04-confirm.webp)

① Replace an invalid invite with the full code. ② Review it. ③ Check the device name and ID. ④ Go back or ⑤ add it.

</details>

<details>
<summary>Send to a group, prepare a folder or accept a transfer</summary>

![Send to one or several devices](docs/screens/05-group.webp)

① Drop directly on a device for one recipient. ② Choose a file first for a group. ③ Select up to four devices. ④ Clear the selection or ⑤ send to the count shown.

![Send from the iOS Share Sheet](docs/screens/22-share-sheet.webp)

In another app, tap **Share → Parcel**. ① Select devices. ② Check the file and size. ③ Tap **Send**.

![Folders and multiple items](docs/screens/06-preparation.webp)

① Choose a folder. ② Parcel prepares it for transfer. ③ Cancel preparation. ④ Review multiple shared items. ⑤ Send the batch to one device.

![Receive a file or folder](docs/screens/07-offers.webp)

Check the sender, ID and size. ① Decline. ② Accept. ③ Group offers disclose sharing of verified pieces during the download.

</details>

<details>
<summary>Check progress, pause, resume or stop</summary>

![Track live transfers](docs/screens/08-progress.webp)

① Connecting. ② Waiting for acceptance. ③ Preparing. ④ Check route and sources. ⑤ Pause. ⑥ Stop. Each row reports its own speed and progress.

![Paused, finishing and interrupted](docs/screens/09-status.webp)

① Resume a local pause. ② A peer must resume its own pause. ③ Verification and ④ extraction finish automatically. ⑤ Dismiss a declined, cancelled or failed entry.

</details>

<details>
<summary>Open downloads, check the route or search</summary>

![Open a completed download](docs/screens/10-received.webp)

① Open a file or folder. ② View details. ③ More actions, including file deletion. ④ Delete a folder after confirmation. ⑤ Switch to Received. ⑥ Search. ⑦ Open downloads.

![Inspect the connection and offer help](docs/screens/11-details.webp)

① Route, time and average speed. ② Sources and bytes from peers. ③ Save location. From More → Help send this file, ④ cancel or ⑤ allow sharing until you quit.

![Search received files on iPad](docs/screens/12-library.webp)

① Search by file or sender. ② Sort by recent, name or size. ③ Current download folder. ④ Change the download folder.

</details>

<details>
<summary>Swipe, share, move or send again</summary>

![Swipe on a phone](docs/screens/13-swipe.webp)

① Tap the dots for all actions. ② Swipe a received file left to ③ share or ④ delete with confirmation.

![Use or reshare any file](docs/screens/14-actions.webp)

① Send again. ② Open system Share. ③ Save a copy. ④ Move. ⑤ Reveal in folder. ⑥ Help send. ⑦ Check details. ⑧ Delete. ⑨ Share or save an unsupported file.

![Send again or stop helping](docs/screens/15-reshare.webp)

① Pick recipients for the received file. ② Send. ③ To end optional sharing earlier, choose Stop helping send in More.

</details>

<details>
<summary>Browse a folder or confirm deletion</summary>

![Browse an extracted folder](docs/screens/16-folders.webp)

① Enter a subfolder. ② Open a file. ③ Share just that file. ④ Request deletion of the whole folder. ⑤ Go back.

![Delete or remove history](docs/screens/17-delete.webp)

① Delete the received file. ② Delete the folder and its contents. ③ Remove a sent folder from history only. Choose **Cancel** to keep everything.

</details>

<details>
<summary>Review a speed test</summary>

![Review a speed test](docs/screens/18-benchmarks.webp)

① Apple Direct may repeat the whole transfer. ② Internet testing uses temporary data and counts towards a hotspot allowance. Decline or start after checking the limits.

![Read a test in progress](docs/screens/19-runs.webp)

① Current Apple Direct run and helper count. ② Stop the internet test. ③ Inspect the previous result. Figures are illustrative.

</details>

<details>
<summary>Empty results and privacy settings</summary>

![Recover an empty view on Android](docs/screens/20-empty.webp)

① Clear the search if there is no match. ② Switch back to Transfers to see outgoing items when Received is empty.

![Review privacy](docs/screens/21-privacy.webp)

① Tap the Parcel logo or ② choose Privacy below Received to review storage, connections and sharing.

</details>

## Where files go

- **Mac** · Finder → Downloads → Parcel
- **Windows** · File Explorer → Downloads → Parcel
- **iPhone and iPad** · Files → On My iPhone or iPad → Parcel → Downloads, unless you selected another folder
- **Android** · Downloads → Parcel

On Mac, use Share → Parcel in Finder. On iPhone and iPad, add **Open Parcel** from Control Center. The Android client accepts files and saves folder archives as ZIP files.

## Build

Use stable Rust, the [Tauri prerequisites](https://v2.tauri.app/start/prerequisites/) and Tauri CLI 2.

```sh
cargo test --locked --workspace
cargo tauri dev
```

Run `cargo run --locked -p parcel -- --local-only` for the local network CLI. Type `help` to see the commands.

[Privacy](PRIVACY.md) · [Support](https://github.com/melodyLeonard/parcel/issues) · [MIT license](LICENSE)
