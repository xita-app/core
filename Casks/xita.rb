# XITA: Xita.app (macOS arm64). 이 저장소를 tap 으로 쓴다.
#
#   brew tap xita-app/core https://github.com/xita-app/core
#   brew install --cask xita-app/core/xita
#
# xita cli·xitad 데몬은 Xita.app 안(Contents/Helpers)에 들어 있다. cask 가 둘을 PATH 에 링크하고,
# 데몬 LaunchAgent 등록은 앱을 처음 열 때 앱이 한다 (또는 `xitad install`).
# brew 의 postflight 는 임시 HOME 의 sandbox 에서 돌아 ~/Library/LaunchAgents·launchctl 을 쓸 수 없다.
#
# formula 가 아니라 cask 다: 미리 빌드한 바이너리만 받으므로 Xcode·Command Line Tools 가 필요 없다.
# 고정 버전이 아니라 설치할 때 GitHub Release 의 가장 새 버전(베타 포함)을 받는다.
# 그 뒤 업데이트는 `xita update` (앱까지 같이, brew upgrade 가 아니다).
require "digest"
require "json"
require "tmpdir"

# 공개 저장소 릴리스 다운로드 전략 (2026-12-14)
# 변경 전 정책: `gh release list`/`gh release download` 를 호출해 `gh` CLI 설치와 로그인을 필수로 요구했다.
# 변경 후 정책: GitHub Releases API 와 `curl` 로 직접 받아 `gh` 없이 설치한다 (`GH_TOKEN`/`GITHUB_TOKEN` 이 있으면 rate limit 완화를 위해 선택적으로 사용).
# 변경 이유: `xita-app/core`·`xita-app/desktop` 공개 전환으로 인증 없이 누구나 설치할 수 있어야 한다.
# 영향 범위: `brew install --cask xita-app/core/xita` 설치 경로. `.sha256` 무결성 검증은 그대로 유지한다.
class XitaReleaseDownloadStrategy < CurlDownloadStrategy
  TAG = /\Av(\d+\.\d+\.\d+)(?:-beta\.(\d+))?\z/

  def fetch(timeout: nil)
    Dir.mktmpdir do |dir|
      stage = File.join(dir, "stage")
      FileUtils.mkdir_p(stage)
      app = download("xita-app/desktop", "Xita-macos-arm64.zip", dir)
      system_command!("/usr/bin/ditto", args: ["-x", "-k", app, stage])
      bundle = File.join(dir, "xita.tar.gz")
      system_command!("/usr/bin/tar", args: ["-czf", bundle, "-C", stage, "."])
      cached_location.dirname.mkpath
      FileUtils.mv(bundle, cached_location, force: true)
    end
    create_symlink_to_cached_download(cached_location)
  end

  private

  def curl_headers
    headers = ["-H", "Accept: application/vnd.github+json", "-H", "User-Agent: xita-cask"]
    token = ENV["GH_TOKEN"] || ENV["GITHUB_TOKEN"]
    headers.concat(["-H", "Authorization: Bearer #{token}"]) if token && !token.empty?
    headers
  end

  # 가장 새 릴리스(베타 포함)의 파일을 받아 .sha256 으로 확인하고 경로를 돌려준다
  def download(repo, asset, dir)
    api_url = "https://api.github.com/repos/#{repo}/releases?per_page=100"
    list = system_command!("/usr/bin/curl", args: ["-fsSL", *curl_headers, api_url], print_stdout: false).stdout
    release = JSON.parse(list)
                  .reject { |r| r["draft"] }
                  .select { |r| TAG.match?(r["tag_name"].to_s) }
                  .max_by do |r|
                    m = TAG.match(r["tag_name"])
                    # 같은 버전이면 안정이 베타보다 새것
                    [Gem::Version.new(m[1]), m[2] ? m[2].to_i : Float::INFINITY]
                  end
    odie "no release found in #{repo}" if release.nil?

    tag = release["tag_name"]
    base = "https://github.com/#{repo}/releases/download/#{tag}"
    ohai "Downloading #{repo} #{tag}"

    file = File.join(dir, asset)
    sha_file = "#{file}.sha256"
    system_command!("/usr/bin/curl", args: ["-fSL", *curl_headers, "-o", file, "#{base}/#{asset}"])
    system_command!("/usr/bin/curl", args: ["-fsSL", *curl_headers, "-o", sha_file, "#{base}/#{asset}.sha256"])

    expected = File.read(sha_file).split.first
    actual = Digest::SHA256.file(file).hexdigest
    odie "sha256 mismatch for #{repo} #{tag}: #{actual} != #{expected}" if expected != actual
    file
  end
end

cask "xita" do
  version :latest
  # 받은 tar 의 sha256 은 위 다운로드에서 릴리스의 .sha256 으로 확인한다
  sha256 :no_check

  url "https://github.com/xita-app/desktop/releases/latest/download/Xita-macos-arm64.zip",
      using: XitaReleaseDownloadStrategy
  name "XITA"
  desc "Product progress and release manager: Xita app, xita cli and xitad daemon"
  homepage "https://github.com/xita-app/core"

  depends_on arch: :arm64
  depends_on macos: :sonoma

  app "Xita.app"
  binary "#{appdir}/Xita.app/Contents/Helpers/xita"
  binary "#{appdir}/Xita.app/Contents/Helpers/xitad"

  # 격리(quarantine) 표시는 지우지 않는다 (2026-11-15)
  # 변경 전 정책: 설치 뒤 Xita.app 의 격리 표시를 지웠다 (공증 전이라 Gatekeeper 에 막히지 않게).
  # 변경 후 정책: 지우지 않는다. 앱은 Developer ID 로 서명·공증·스테이플해서 내므로 Gatekeeper 가 그대로 연다.
  # 변경 이유: 공증 배포로 바뀌어 지울 이유가 없다 — Gatekeeper 를 우회하는 것처럼 보이지 않게 (소유자 2026-11-15).
  # 영향 범위: brew cask 설치. 앱 안의 xita·xitad 도 공증된 앱의 일부로 열린다.

  # `xitad install` 로 등록한 LaunchAgent 를 내리고 plist 를 지운다
  uninstall launchctl: "app.xita.xitad"

  caveats <<~EOS
    Open Xita.app once (registers the daemon): open -a Xita
    Connect a provider:                     xita connect
    Update (not brew upgrade):              xita update
  EOS
end
