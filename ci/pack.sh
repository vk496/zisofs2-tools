#!/bin/sh
# Pack a built program into dist/NAME.tar.gz (or NAME.zip) with the manual page,
# shell completions, licence and specifications.
# Usage: ci/pack.sh NAME PROGRAM [tar|zip]
set -eu
name=$1
bin=$2
fmt=${3:-tar}
case $bin in
*.exe) exe=zisofs2.exe ;;
*) exe=zisofs2 ;;
esac

rm -rf "$name"
mkdir -p "$name/completions" dist
cp "$bin" "$name/$exe"
"$bin" man > "$name/zisofs2.1" || echo "warning: could not run $bin for the manual page"
for shell in bash zsh fish powershell; do
    case $shell in
    powershell) file=zisofs2.ps1 ;;
    *) file=zisofs2.$shell ;;
    esac
    "$bin" completions $shell > "$name/completions/$file" ||
        echo "warning: could not run $bin for completions"
done
cp README.md LICENSE zisofs2_format.txt zisofs_format.txt "$name/"

if [ "$fmt" = zip ]; then
    7z a -tzip "dist/$name.zip" "$name" > /dev/null
else
    tar czf "dist/$name.tar.gz" "$name"
fi
ls -l dist
