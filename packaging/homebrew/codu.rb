# typed: strict
# frozen_string_literal: true

class Codu < Formula
  desc "Browse and clean local Codex, AGY and Claude Code sessions in the terminal"
  homepage "https://github.com/ActivationEnergy/codu"
  url "https://github.com/ActivationEnergy/codu/archive/refs/tags/v0.4.0.tar.gz"
  version "0.4.0"
  sha256 "9507a2d42766e61b637fab5692d9c233334bda7d490fa679143155a8e4d43b19"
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
  end
end
