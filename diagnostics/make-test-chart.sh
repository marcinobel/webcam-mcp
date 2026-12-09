#!/bin/sh
# Generate a synthetic 4K test chart for camera sharpness checks (plan §3.2).
# An 8-pixel checkerboard stresses 1:1 detail without any personal imagery.
set -eu
out="${1:-samples/synthetic-4k-test-chart.png}"
mkdir -p "$(dirname "$out")"
magick -size 8x8 pattern:checkerboard -write mpr:tile +delete \
    -size 3840x2160 tile:mpr:tile "$out"
echo "wrote $out"
