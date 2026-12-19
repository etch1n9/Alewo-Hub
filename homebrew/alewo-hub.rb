class AlewoHub < Formula
  desc "Code Mode MCP Gateway — collapses N servers x M tools into 2 tools"
  homepage "https://github.com/@RELEASE_REPOSITORY@"
  version "1.1.0"
  license "FSL-1.1-ALv2"

  on_macos do
    depends_on macos: :ventura
    if Hardware::CPU.arm?
      url "https://github.com/@RELEASE_REPOSITORY@/releases/download/v#{version}/alewo-hub-v#{version}-macos-aarch64.tar.gz"
      sha256 "@SHA256_macos-aarch64@"
    else
      url "https://github.com/@RELEASE_REPOSITORY@/releases/download/v#{version}/alewo-hub-v#{version}-macos-x86_64.tar.gz"
      sha256 "@SHA256_macos-x86_64@"
    end
  end

  on_linux do
    url "https://github.com/@RELEASE_REPOSITORY@/releases/download/v#{version}/alewo-hub-v#{version}-linux-x86_64.tar.gz"
    sha256 "@SHA256_linux-x86_64@"
  end

  def install
    bin.install "alewo-hub"
    bin.install "alewo-hub-worker"
    share.install "alewo.toml.example"
  end

  test do
    assert_match "alewo-hub #{version}", shell_output("#{bin}/alewo-hub --version")
  end
end
