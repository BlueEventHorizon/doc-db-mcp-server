# NOTE: Comments in this Formula are intentionally written in English,
# following the de facto Homebrew ecosystem convention (homebrew-core and
# nearly all personal taps use English-only). This is an explicit, scoped
# exception to the project-wide "Japanese comments in source code" policy.
#
# Rationale: a Formula is an interface to the Homebrew ecosystem (anyone
# can run `brew edit doc-db`; the file is a candidate for future
# homebrew-core submission; external contributors familiar with Homebrew
# expect English). Keeping it English minimizes friction.
#
# Design references:
#   docs/specs/install/design/DES-002 §3.2 (Formula skeleton)
#   docs/specs/install/requirements/APP-002 (FML-01〜08, VER-01〜09, GUI-01〜05)

class DocDb < Formula
  LEGACY_GO_REVISION = "dcb08abfcaa5491d762b94d4a77369931d5011ad".freeze
  PRE_LOCAL_RUST_REVISION = "0ee164177c0ee7475ee522691f15216b0f296069".freeze
  # Last release whose control script cannot be installed as doc-db-ctl.
  PRE_CTL_REVISION = "3d573a595214efc5b05592f964d76380bec8b166".freeze

  desc "Hybrid search MCP server for Markdown documents"
  homepage "https://github.com/BlueEventHorizon/doc-db-mcp-server"
  # url + tag + revision pin the exact commit (FML-02 / VER-06 / VER-07).
  # tag follows v{version} convention; revision is the commit SHA of that tag.
  # Both values must be updated together at release time and validated by
  # scripts/verify_version_consistency.sh and scripts/verify_release_tag.sh.
  url "https://github.com/BlueEventHorizon/doc-db-mcp-server.git",
      tag:      "v0.6.7",
      revision: "3d573a595214efc5b05592f964d76380bec8b166"
  license "MIT"

  bottle do
    root_url "https://github.com/BlueEventHorizon/doc-db-mcp-server/releases/download/v0.6.7"
    sha256 cellar: :any_skip_relocation, arm64_tahoe: "d5de28308f5e623cbbb3d3944a6a2756f4884ba06b58ab2788c14e08c126fc61"
    sha256 cellar: :any_skip_relocation, arm64_sequoia: "50945651cf22d4f4e9e378b641c80b031b012d8b5193d0bfed2a754622de52dc"
  end

  # scripts/bottles.py inserts the verified bottle block above this line.
  # Keep build-only dependencies for Macs without a compatible bottle.
  # macOS 13 (Ventura) minimum (PRE-03).
  depends_on macos: :ventura
  # v0.3.4 still points at the Go source. The next release contains Cargo.toml.
  if stable.specs[:revision] == LEGACY_GO_REVISION
    depends_on "go" => :build
  else
    depends_on "rust" => :build
    depends_on "cmake" => :build
  end

  def fetch
    if active_spec.specs[:revision] == LEGACY_GO_REVISION
      ENV["GOTOOLCHAIN"] = "local"
      system "go", "mod", "download"
    else
      system "cargo", "fetch", *std_cargo_fetch_args
    end
  end

  def install
    if active_spec.specs[:revision] == LEGACY_GO_REVISION
      ENV["GOPROXY"] = "off"
      ENV["GOTOOLCHAIN"] = "local"
      system "go", "build", *std_go_args(ldflags: "-X main.version=#{version}"), "./cmd/docdb"
    else
      system "cargo", "install", *std_cargo_args
    end

    # Ship the config sample so caveats can `cp` it to ~/.doc-db (GUI-04).
    (share/"doc-db").install "doc-db.yaml.example"
    if local_inference_source?
      (share/"doc-db").install "scripts/local/provision_models.py"
    end
    # Status/stop/start/restart for a user-registered LaunchAgent (FML-08).
    bin.install "scripts/doc_db_server.sh" => "doc-db-ctl" if ctl_source?
  end

  def local_inference_source?
    ![LEGACY_GO_REVISION, PRE_LOCAL_RUST_REVISION].include?(active_spec.specs[:revision])
  end

  def ctl_source?
    local_inference_source? && active_spec.specs[:revision] != PRE_CTL_REVISION
  end

  def ctl_guide
    return "" unless ctl_source?

    <<~EOS.gsub(/^(?=.)/, "   ")

      If you run doc-db as a LaunchAgent (see docs/doc-db-mac-autostart.md),
      control it with:
        doc-db-ctl status|stop|start|restart
      Run `doc-db-ctl restart` after `brew upgrade` to use the new version.
    EOS
  end

  def provider_setup
    unless local_inference_source?
      return <<~EOS
        2) Export your OpenAI API key (keep the key out of YAML):
             export OPENAI_API_DOCDB_KEY=...
      EOS
    end

    <<~EOS
      2) Choose a provider in doc-db.yaml:
           openai: Set provider.select to openai and export OPENAI_API_DOCDB_KEY
                   (or OPENAI_API_KEY). Keep the key out of YAML.
           local:  Set provider.select to local. No API key is needed.
           auto:   With a key, probe OpenAI first and use local if the probe fails.
                   Without a key, use local. This decision happens at startup.

         For local inference, use Text Embeddings Inference 1.10.0 on macOS
         with Apple Silicon (Metal) and 32 GB of memory. Tests were run only
         on a 64 GB Mac; startup temporarily used more memory, and Macs with
         less than 64 GB have not been verified.

         Put text-embeddings-router on PATH and prepare the pinned models once
         in ~/.doc-db/models (Python 3; downloads from Hugging Face):
           python3 "#{share}/doc-db/provision_models.py" download

         doc-db starts and stops both TEI processes when it selects local.
         It uses local files only at startup. See the README for custom paths.
    EOS
  end

  def caveats
    <<~EOS
      doc-db is installed as `doc-db` and is on your PATH.
      doc-db speaks MCP over Streamable HTTP (DES-001 §1). You must start
      the server before any MCP client can connect to it.

      1) Configuration is stored in ~/.doc-db/doc-db.yaml.
         Versions that support automatic setup create it at first startup.
         For older versions, or to edit defaults before startup:
           mkdir -p ~/.doc-db
           if [ ! -e ~/.doc-db/doc-db.yaml ] && [ ! -L ~/.doc-db/doc-db.yaml ]; then
             cp #{share}/doc-db/doc-db.yaml.example ~/.doc-db/doc-db.yaml
           fi
           # Edit ~/.doc-db/doc-db.yaml (port, db_path, embedding model, etc.).

      #{provider_setup}

      3) Start the server (foreground; use launchd or similar for persistence):
           doc-db
           # Listens on the port specified in doc-db.yaml (default 58080).#{ctl_guide.chomp}

      4) Register with Claude Code (Streamable HTTP transport):
           # User scope (all of your projects):
           claude mcp add --transport http -s user doc-db http://localhost:58080/mcp
           # Local scope (this project only):
           claude mcp add --transport http doc-db http://localhost:58080/mcp

      5) Register with Claude Desktop. Add to
         ~/Library/Application Support/Claude/claude_desktop_config.json:

           {
             "mcpServers": {
               "doc-db": {
                 "url": "http://localhost:58080/mcp"
               }
             }
           }

         Then restart the Claude app.
         (If you change `server.port` in doc-db.yaml, update the URL here too.)

      Full documentation: #{homepage}
    EOS
  end

  test do
    require "json"
    require "net/http"
    require "socket"
    require "timeout"
    require "yaml"

    assert_equal version.to_s, shell_output("#{bin}/doc-db --version").strip
    assert_match "doc-db-ctl", shell_output("#{bin}/doc-db-ctl --help") if ctl_source?

    # Homebrew gives each test its own home directory. Use the installed
    # sample and talk only to the child process on a loopback port.
    sample = YAML.safe_load_file(share/"doc-db/doc-db.yaml.example")
    assert sample.fetch("server").fetch("port").positive?
    # Earlier pinned sources do not support the local provider.
    next unless local_inference_source?

    assert_path_exists share/"doc-db/provision_models.py"

    port = TCPServer.open("127.0.0.1", 0) { |socket| socket.local_address.ip_port }
    sample.fetch("server")["port"] = port
    sample.fetch("server")["db_path"] = (testpath/"docdb.sqlite").to_s
    sample.fetch("provider")["select"] = "local"
    local = sample.fetch("local")
    local["manage_tei"] = false
    assert_equal 768, local.fetch("dim")
    local["db_path"] = (testpath/"docdb.local.sqlite").to_s
    sample["log"] = { "path" => "stderr", "level" => "warn" }
    (testpath/".doc-db").mkpath

    log = testpath/"server.log"
    stub = TCPServer.new("127.0.0.1", 0)
    begin
      stub_url = "http://127.0.0.1:#{stub.local_address.ip_port}"
      local["base_url"] = stub_url
      local["rerank_base_url"] = stub_url
      (testpath/".doc-db/doc-db.yaml").write(sample.to_yaml)
      vector = [1.0] + Array.new(767, 0.0)
      worker = Thread.new do
        loop do
          stub.accept.tap do |connection|
            begin
              line = connection.gets
              headers = {}
              while (header = connection.gets) && header != "\r\n"
                name, value = header.split(":", 2)
                headers[name.downcase] = value&.strip
              end
              body = connection.read(Integer(headers.fetch("content-length", "0")))
              if line&.start_with?("POST /v1/embeddings ") && !headers.key?("authorization") &&
                 JSON.parse(body).fetch("input").size == 1
                status = "200 OK"
                payload = { data: [{ index: 0, embedding: vector }] }.to_json
              else
                status = "400 Bad Request"
                payload = "{}"
              end
              connection.write("HTTP/1.1 #{status}\r\nContent-Type: application/json\r\n" \
                               "Content-Length: #{payload.bytesize}\r\nConnection: close\r\n\r\n#{payload}")
            ensure
              connection.close
            end
          end
        end
      end
      pid = Process.spawn({ "OPENAI_API_DOCDB_KEY" => nil, "OPENAI_API_KEY" => nil },
                          (bin/"doc-db").to_s, out: log.to_s, err: [:child, :out])
      Timeout.timeout(45) do
        loop do
          if Process.waitpid(pid, Process::WNOHANG)
            pid = nil
            flunk "MCP server exited during startup:\n#{log.read}"
          end
          TCPSocket.open("127.0.0.1", port, &:close)
          break
        rescue Errno::ECONNREFUSED
          sleep 0.05
        end
      end

      http = Net::HTTP.new("127.0.0.1", port, nil)
      http.open_timeout = 2
      http.read_timeout = 3
      headers = { "Accept" => "application/json, text/event-stream", "Content-Type" => "application/json" }
      initialize_request = {
        jsonrpc: "2.0", id: 1, method: "initialize",
        params:  {
          protocolVersion: "2025-03-26", capabilities: {}, clientInfo: { name: "brew-test", version: "0" },
        },
      }
      response = http.post("/mcp", initialize_request.to_json, headers)
      assert_equal "200", response.code, response.body
      payload = if response["content-type"].to_s.include?("text/event-stream")
        response.body.lines.filter_map { |line| line.delete_prefix("data:").strip if line.start_with?("data:") }
                .find { |data| !data.empty? }
      else
        response.body
      end
      assert payload, "No MCP response payload"
      result = JSON.parse(payload)
      assert_equal 1, result.fetch("id")
      assert_equal "doc-db", result.dig("result", "serverInfo", "name")
      assert_equal version.to_s, result.dig("result", "serverInfo", "version")
    rescue Timeout::Error
      flunk "MCP startup or initialize timed out:\n#{log.read}"
    ensure
      if pid
        begin
          Process.kill("TERM", pid)
        rescue Errno::ESRCH
          # The server already exited.
        end
        begin
          Timeout.timeout(3) { Process.wait(pid) }
        rescue Timeout::Error
          begin
            Process.kill("KILL", pid)
          rescue Errno::ESRCH
            # The server exited during cleanup.
          end
          Process.wait(pid)
        end
      end
      worker&.kill
      worker&.join
      stub.close
    end
  end
end
