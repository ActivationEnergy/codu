# typed: strict
# frozen_string_literal: true

class Codu < Formula
  desc "Browse local Codex, AGY, Claude Code and DeepSeek Harness sessions"
  homepage "https://github.com/ActivationEnergy/codu"
  url "https://github.com/ActivationEnergy/codu/archive/refs/tags/v0.5.0.tar.gz"
  version "0.5.0"
  sha256 "a31e410d4da512d26817a451268ebb439fbaae3f0e40c1fc0ac77f4f1e47fd37"
  license "MIT"

  depends_on "rust" => :build

  def install
    system "cargo", "install", *std_cargo_args
  end

  test do
    assert_match "codu #{version}", shell_output("#{bin}/codu --version")
    (testpath/"agy/brain/example").mkpath
    ENV["AGY_HOME"] = (testpath/"agy").to_s
    sessions = JSON.parse(shell_output("#{bin}/codu --source agy --json -q status:orphan"))
    assert_equal 1, sessions.length
    assert_equal "example", sessions.first.fetch("session_id")
    assert_equal "needs_local_flag", sessions.first.fetch("delete_mode")

    ENV["DSH_HOME"] = (testpath/"dsh").to_s
    header = { type: "session", version: 4, id: "sample", createdAt: 1, isSeeded: false, delegationDepth: 0 }
    (testpath/"dsh/sessions/demo/sample/session.v4.jsonl").write("#{header.to_json}\n")
    row = JSON.parse(shell_output("#{bin}/codu --source dsh --json --allow-local-delete")).fetch(0)
    assert_equal "sample", row.fetch("session_id")
    assert_equal "unavailable", row.fetch("delete_mode")
  end
end
