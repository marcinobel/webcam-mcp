# Homebrew formula template. The release workflow renders __VERSION__ and
# __SHA256__ and uploads the result as `webcam-mcp.rb` on the GitHub Release.
# To publish a tap, copy that asset into a `homebrew-<tap>` repository as
# `Formula/webcam-mcp.rb`, then:
#
#   brew install <owner>/<tap>/webcam-mcp
class WebcamMcp < Formula
  desc "MCP server for macOS webcams"
  homepage "https://github.com/marcinobel/webcam-mcp"
  url "https://github.com/marcinobel/webcam-mcp/releases/download/__VERSION__/webcam-mcp-__VERSION__-macos-universal.tar.gz"
  sha256 "__SHA256__"
  license any_of: ["MIT", "Apache-2.0"]
  depends_on macos: :sonoma

  def install
    bin.install "webcam-mcp"
  end

  def caveats
    <<~EOS
      The first capture triggers the macOS camera permission prompt.
      Register the server in your MCP client:
        {"mcpServers":{"webcam":{"command":"#{opt_bin}/webcam-mcp"}}}
    EOS
  end

  test do
    system "#{bin}/webcam-mcp", "--help"
  end
end
