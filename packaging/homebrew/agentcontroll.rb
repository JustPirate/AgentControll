class Agentcontroll < Formula
  desc "Local-first control plane for coding agents (Antigravity, Claude Code, Codex, Devin CLI)"
  homepage "https://github.com/JustPirate/AgentControll"
  url "https://github.com/JustPirate/AgentControll/archive/refs/tags/v1.1.0.tar.gz"
  license "MIT"
  head "https://github.com/JustPirate/AgentControll.git", branch: "main"

  depends_on "rust" => :build

  def install
    system "cargo", "build", "--release", "--locked", "--workspace"
    bin.install "target/release/agentcontroll"
    bin.install "target/release/agent-control"
    bin.install "target/release/ac"
    bin.install "target/release/agentcontrold"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/agentcontroll --version")
    assert_match version.to_s, shell_output("#{bin}/ac --version")
  end
end
