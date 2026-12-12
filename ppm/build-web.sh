#!/usr/bin/env bash
# PPM 포크 웹 빌드: 한글 글꼴(NanumGothic, OFL-1.1)을 넣어 dist/web 을 만든다.
# 이 글꼴, 한글 글꼴 세트(나눔명조, 나눔고딕코딩, Black Han Sans, Pretendard), 일본어 대체 글꼴(BIZ UDPGothic Regular)과 Office 호환 글꼴(Carlito, Caladea, Liberation)만 들어간다(업스트림 릴리스에 있던 다른 글꼴은 빠진다).
# CRAFT_FONTS_EMBED=base 를 주면 기본 글꼴(NanumGothic Regular · Bold, 세트에 있으면 BIZ UDPGothic Regular)만 wasm 에 넣고 나머지 세트는 뺀다: wasm 이 수십 MB 줄어 처음 받는 시간이 짧아진다.
#   뺀 글꼴은 dist/web/fonts 에 파일로 두고, 도면이 그 글꼴을 쓸 때 앱이 받아 온 뒤 글자를 다시 그린다(받기 전과 못 받았을 때는 대체 글꼴로 그린다).
#   무엇을 뺄지는 manifest.txt 에서 정해진다(crates/fonts/build.rs): 세트에 글꼴을 더하면 그 글꼴도 받아 오는 글꼴이 된다.
# 필요: Rust 1.95+ (기본 1.99.1), wasm32-unknown-unknown target, trunk 0.21+
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
export CRAFT_FONTS_DIR="$root/ppm/fonts-ko"
export RUSTUP_TOOLCHAIN="${RUSTUP_TOOLCHAIN:-1.99.1}"
app=cadcraft-web
cd "$root/apps/$app"
# 이번 빌드가 만든 wasm 을 가려내기 위한 시각 표식.
stamp="$(mktemp)"
trap 'rm -f "$stamp"' EXIT
# ppm-host: host mode only (no local open/save/print; opened outside PPM it shows a notice). The Korean font filter of the web build is lifted.
# 인자 없음: release(PR·배포용). --fast: 로컬 확인용(LTO 없음, wasm-opt 건너뜀, 크기 큼).
case "${1:-}" in
  "") trunk build --release --features ppm-host ;;
  --fast) trunk build --cargo-profile web-fast --features ppm-host ;;
  *) echo "usage: $0 [--fast]" >&2; exit 2 ;;
esac
# OFL-1.1 §2: the license travels with the embedded font.
mkdir -p "$root/dist/web/licenses"
cp "$root/ppm/fonts-ko/fonts/nanum-gothic/OFL.txt" "$root/dist/web/licenses/NanumGothic-OFL.txt"
# Office 호환 글꼴(Carlito, Caladea, Liberation): 글꼴마다 자기 라이선스(Caladea만 Apache-2.0)가 함께 간다.
for dir in carlito caladea liberation-sans liberation-serif liberation-mono nanum-myeongjo nanum-gothic-coding black-han-sans pretendard biz-udpgothic; do
  for lic in "$root/ppm/fonts-ko/fonts/$dir/OFL.txt" "$root/ppm/fonts-ko/fonts/$dir/LICENSE.txt" "$root/ppm/fonts-ko/fonts/$dir/LICENSE"; do
    [ -f "$lic" ] && cp "$lic" "$root/dist/web/licenses/$dir-$(basename "$lic")"
  done
done
# CRAFT_FONTS_EMBED=base: wasm 에서 뺀 글꼴을 앱 옆(dist/web/fonts)에 둔다. 앱은 manifest 의 경로 그대로(fonts/<폴더>/<파일>) 받아 온다.
# 뺀 글꼴의 경로는 wasm 에 글자로 들어 있으므로(LAZY_FONTS), manifest 의 파일 가운데 이번 빌드의 wasm 이 이름을 아는 것만 옮긴다: 빌드와 파일이 어긋나지 않는다.
rm -rf "$root/dist/web/fonts"
if [ "${CRAFT_FONTS_EMBED:-}" = base ]; then
  built_wasm="$(find "$root/dist/web" -maxdepth 1 -name '*_bg.wasm' -newer "$stamp" | head -n 1)"
  if [ -z "$built_wasm" ]; then
    echo "error: 이번 빌드의 wasm 을 dist/web 에서 찾지 못했다" >&2
    exit 1
  fi
  lazy_fonts=0
  while IFS= read -r file; do
    [ -n "$file" ] || continue
    if grep -aqF "$file" "$built_wasm"; then
      mkdir -p "$root/dist/web/$(dirname "$file")"
      cp "$root/ppm/fonts-ko/$file" "$root/dist/web/$file"
      lazy_fonts=$((lazy_fonts + 1))
    fi
  done < <(grep -v '^[[:space:]]*#' "$root/ppm/fonts-ko/fonts/manifest.txt" | awk -F' [|] ' 'NF >= 3 { print $3 }')
  if [ "$lazy_fonts" = 0 ]; then
    echo "error: CRAFT_FONTS_EMBED=base 인데 wasm 에 받아 올 글꼴 목록이 없다(글꼴 세트가 그대로 들어갔다)" >&2
    exit 1
  fi
  echo "fonts: wasm 에서 뺀 글꼴 $lazy_fonts 개를 dist/web/fonts 에 두었다"
fi
# 관리자 화면이 읽는 명령 목록(표와 같은지는 ui-egui 테스트가 확인한다).
cp "$root/ppm/commands.json" "$root/dist/web/commands.json"
