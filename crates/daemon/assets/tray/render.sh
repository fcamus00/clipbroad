#!/bin/sh
# Renders each SVG here to the 64x64 PNG that the daemon embeds: black, with the shape's coverage
# in the alpha channel. Needs rsvg-convert and ImageMagick. Run it after editing an SVG and commit
# both files.
set -eu
cd "$(dirname "$0")"
for svg in *.svg; do
    rsvg-convert -w 64 -h 64 "$svg" | magick - -strip -define png:color-type=4 -define png:bit-depth=8 "${svg%.svg}.png"
done
