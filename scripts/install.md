## 설치

### macOS (Apple Silicon) — 앱 + CLI

```sh
brew tap xita-app/core https://github.com/xita-app/core
brew install --cask xita-app/core/xita    # Xita.app + xita cli + xitad 데몬
open -a Xita                              # 처음 한 번: 데몬 등록 (로그인 시 자동 실행)
xita connect                              # 사용할 LLM provider 연결
```

### 리눅스 (arm64·amd64) · macOS CLI 만 — 한 줄 설치

```sh
curl -fsSL https://raw.githubusercontent.com/xita-app/core/main/scripts/install.sh | sh -s -- --beta
xita connect
```

- `~/.local/bin` 에 `xita`·`xitad` 를 넣습니다 (`--prefix` 로 바꿈). 안정 릴리스만 받으려면 `--beta` 를 뺍니다.
- 리눅스에서 클립보드 그림 붙이기(Ctrl+V)는 Wayland 면 `wl-clipboard`, X11 이면 `xclip` 이 필요합니다. 큰 그림은 ImageMagick 으로 줄입니다.
- 이미 설치했다면 `xita update` 로 업데이트합니다 (앱이 있으면 xita 데스크탑·xita cli·데몬을 함께). 베타까지 받으려면 한 번 `xita update --beta` (또는 설정의 "베타 업데이트 받기")를 켜 둡니다.
- 제거: 앱은 `brew uninstall --cask xita`, 한 줄 설치는 `rm ~/.local/bin/xita ~/.local/bin/xitad` (설정과 세션은 `~/.xita` 에 남습니다).
