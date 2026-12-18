class Overload < Formula
  desc "macOS terminal tool to find and kill resource-hungry processes fast"
  homepage "https://github.com/latreon/overload"
  license "MIT"

  head do
    url "https://github.com/latreon/overload.git", branch: "main"
    depends_on "rust" => :build
  end

  depends_on :macos

  on_macos do
    on_arm do
      url "https://github.com/latreon/overload/releases/download/v0.5.0/overload-aarch64-apple-darwin.tar.gz"
      sha256 "c3b313b461d62aac4fe38ec968e298ddc981886b3b8ecda562cd9ac17e2cb508"
    end
    on_intel do
      url "https://github.com/latreon/overload/releases/download/v0.5.0/overload-x86_64-apple-darwin.tar.gz"
      sha256 "1993b266012c28fbf84c9bd15acac6976121ae86a8f8188dbbcd4f39e6d41eeb"
    end
  end

  def install
    if build.head?
      system "cargo", "install", *std_cargo_args
    else
      bin.install "overload"
    end
  end

  test do
    assert_match "overload", shell_output("#{bin}/overload --help")
  end
end
