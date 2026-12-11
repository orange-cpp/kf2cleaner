# KF2 Cleaner

A Windows x64 egui/eframe cleaner for the Steam release of Killing Floor 2 v1150.

[Download KF2Cleaner.exe](https://github.com/orange-cpp/kf2cleaner/releases/latest/download/KF2Cleaner.exe).

The cleaner and its runtime locate the patch sites and UE3 code with unique signatures. The original executable still needs to match the verified Steam v1150 build. Existing installations with the previous KF2Cleaner runtime can update it from the GUI.

1. Close KF2 and run `KF2Cleaner.exe`. Select the KF2 install folder and scan it.
2. Click **Back up and patch**. The cleaner verifies the original executable, saves `Binaries\Win64\KFGame.exe.kf2cleaner-original`, and installs the patch and its cosmetic filter runtime. The patch also skips the Tripwire catalog override download, matching the tested configuration.
3. Click **Delete tested packages…** to review and confirm permanent deletion. The cleaner checks the SHA-256 of each candidate against the tested install before removing it. The list includes up to 456 packages and 25.66 GiB. If Windows denies write access, run the cleaner as administrator.
4. **Restore executable** reinstalls the byte-verified backup. Use Steam **Verify integrity of game files** to download any deleted assets. Steam verification can also restore the stock executable.

The removal list passed the main menu and solo startup on Burning Paris, Santa's Workshop, and Biolapse. Other maps, online matches, store and inventory previews remain untested. The runtime shipped by the cleaner provides the tested cosmetic filters without the overlay.

The runtime hides the promotional carousel, the Vault, Inventory, and Store tabs, the Item Server Connection badge, and the objectives panel on the main menu. When connected to a remote server, it keeps stock HUD and menu classes, filters custom HUD drawing callbacks, and blocks custom Scaleform movies. Workshop maps and package downloads still use the game's normal connection flow.

Some online maps require the stock `CHR_DoshVault03_MAT.upk` for joining. If an earlier build removed it, restore that original package in `KFGame\BrewedPC\Packages\Characters\Cosmetics`.

## LZ4 package compression

Close KF2 and apply the current patch or **Update runtime**. Click **Compress remaining packages** to convert eligible `.upk` and `.kfm` files in `KFGame\BrewedPC\Packages` and `Maps`. The cleaner keeps the original filenames and verifies the full decoded contents before replacing each file. The runtime reads independent LZ4 blocks on demand. Files in the tested removal list stay available for the regular cleanup button.

The fast compression pass saves checked files in `.kf2cleaner-lz4.jsonl` in the installation folder. **Compress remaining packages** is disabled once every eligible file has been checked. Scan again after Steam adds or updates packages.

Use **Recompress with LZ4 HC level 9** to try higher compression on packages that the cleaner has already compressed. This pass takes longer and replaces a package only if the verified replacement takes up less disk space. The same runtime reads both versions.

If you close the cleaner during recompression, run the same action again to continue. KF2Cleaner saves completed checks in `.kf2cleaner-hc9.jsonl` in the installation folder and skips those packages while they remain unchanged.

Use **Decompress packages** to restore the original asset bytes. Allow enough free space for the files to expand. Decompress before using **Restore executable**. Steam Verify can also restore stock assets and the executable.

## Build

In an x64 Visual Studio developer shell, run:

```powershell
cargo build --release --locked --manifest-path runtime/Cargo.toml
cargo build --release --locked
```

The GUI binary is `target/release/kf2cleaner.exe`. The cleaner embeds the runtime DLL and installs it beside KFGame.exe when you patch.

GitHub Actions builds and tests the Windows executable for pushes and pull requests to `main`. Push a version tag matching `Cargo.toml`, such as `v1.0.1`, to publish the tested executable on GitHub Releases.
