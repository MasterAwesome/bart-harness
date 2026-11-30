#!/bin/sh
set -eu

release=https://github.com/MasterAwesome/bart-harness/releases/latest/download

case "$(uname -s)-$(uname -m)" in
Linux-x86_64) asset=bart-linux-x86_64 ;;
Linux-aarch64) asset=bart-linux-aarch64 ;;
Darwin-arm64) asset=bart-darwin-arm64 ;;
Darwin-x86_64) asset=bart-darwin-x86_64 ;;
*)
	echo 'Bart supports Linux and macOS on x86_64 and ARM64.' >&2
	exit 1
	;;
esac

dir=$HOME/.local/bin
mkdir -p "$dir"
tmp=$(mktemp -d "$dir/.bart-install.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
trap 'exit 1' HUP INT TERM
cd "$tmp"

curl -fsSL -o "$asset" "$release/$asset"
curl -fsSL -o SHA256SUMS "$release/SHA256SUMS"
sha256() {
	if command -v sha256sum >/dev/null; then
		sha256sum "$@"
	else
		shasum -a 256 "$@"
	fi
}
if ! grep " $asset\$" SHA256SUMS >expected || ! sha256 -c expected >/dev/null; then
	echo 'Checksum verification failed; Bart was not installed.' >&2
	exit 1
fi

chmod 755 "$asset"
mv -f "$asset" "$dir/bart"
echo "Installed Bart to $dir/bart"
case ":$PATH:" in
*":$dir:"*) exit 0 ;;
esac

path_ready=true
add_path() {
	if grep -Fqx "$line" "$1" 2>/dev/null; then return; fi
	if printf '\n%s\n' "$line" >> "$1"; then
		echo "Updated $1"
	else
		path_ready=false
		echo "Could not update $1. To enable the bart command permanently, add this line to your shell startup file:"
		echo '  export PATH="$HOME/.local/bin:$PATH"'
	fi
}

line='case ":$PATH:" in *":$HOME/.local/bin:"*) ;; *) export PATH="$HOME/.local/bin:$PATH" ;; esac'
shell=${SHELL:-}
case "${shell##*/}" in
bash)
	profile=$HOME/.profile
	for file in .bash_profile .bash_login; do
		if [ -f "$HOME/$file" ]; then profile=$HOME/$file; break; fi
	done
	add_path "$profile"
	add_path "$HOME/.bashrc"
	;;
zsh)
	rcdir=${ZDOTDIR:-$HOME}
	mkdir -p "$rcdir" || :
	add_path "$rcdir/.zshrc"
	;;
*)
	echo "Add $dir to PATH in your shell settings, or run $dir/bart directly."
	exit 0
	;;
esac
if [ "$path_ready" = true ]; then
	echo 'Open a new terminal to use bart, or run ~/.local/bin/bart now.'
else
	echo 'Bart is installed. Run ~/.local/bin/bart to start now.'
fi
