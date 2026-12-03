cask "correctr" do
  version "0.1.0"
  # PLACEHOLDER — not a real digest. Do not publish this cask until the v0.1.0
  # GitHub Release exists. Replace the line below with the Correctr.dmg checksum
  # from that release's SHA256SUMS asset (or `shasum -a 256 Correctr.dmg`).
  sha256 "0000000000000000000000000000000000000000000000000000000000000000"

  url "https://github.com/weiykong/correctr/releases/download/v#{version}/Correctr.dmg"
  name "Correctr"
  desc "AI text corrector and translator for the macOS menu bar"
  homepage "https://github.com/weiykong/correctr"

  livecheck do
    url :url
    strategy :github_latest
  end

  depends_on macos: :monterey

  app "Correctr.app"

  # The app is ad-hoc signed (no Developer ID) and is not notarized, so
  # Gatekeeper quarantines it. Homebrew's official tap cannot carry it for
  # this reason; this tap exists so `brew install --cask correctr` works
  # once the placeholder sha256 above has been replaced.

  caveats <<~EOS
    Correctr is ad-hoc signed and not notarized. If macOS refuses to open it:

      xattr -dr com.apple.quarantine /Applications/Correctr.app

    Then open the app again. Grant Accessibility on first launch
    (System Settings → Privacy & Security → Accessibility), and grant it
    again after every update. The ad-hoc signature changes each release,
    so macOS drops the previous grant.

    API keys live in the login keychain under the service "app.correctr".
    Uninstalling the cask does not delete those items.
  EOS

  zap trash: [
    "~/Library/Application Support/Correctr",
    "~/Library/Application Support/app.correctr",
    "~/Library/Caches/app.correctr",
    "~/Library/Preferences/app.correctr.plist",
    "~/Library/Saved Application State/app.correctr.savedState",
  ]
end
