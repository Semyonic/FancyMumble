# FancyMumble Decky plugin

Quick Access Menu panel for FancyMumble in Steam Deck Game Mode. It runs the
FancyMumble AppImage in the background as the user service
`fancymumble-deck.service` (`--background`, only while Game Mode runs) and
talks to the app's control socket.

Panel: service on/off, saved server picker, Connect/Disconnect, Mute, Deafen,
channels with who is talking, Join.

Requirements: a FancyMumble AppImage built from this branch at
`~/Applications/FancyMumble.AppImage` (overridable in `settings.json` in the
plugin's settings dir) and at least one server saved from the desktop app.

Build on a dev machine:

    pnpm -C decky-plugin install
    pnpm -C decky-plugin build
    python3 -m unittest discover -s decky-plugin/tests

Install on the Deck (plugin folder is owned by root):

    rsync -a --delete --exclude node_modules decky-plugin/ deck@steamdeck.local:fancymumble-plugin/
    ssh -t deck@steamdeck.local 'sudo rm -rf ~/homebrew/plugins/fancymumble && sudo cp -r ~/fancymumble-plugin ~/homebrew/plugins/fancymumble && sudo systemctl restart plugin_loader'
