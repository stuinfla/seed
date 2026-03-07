================================================================
  COGNITUM SEED
  by RuVector  |  cognitum.one
================================================================

  Your portable neural intelligence anchor.

  Plug it in. It runs. In less than 15 seconds you have
  portable intelligence you can inspect and experiment with.


QUICK START
----------------------------------------------------------------

  Step 1: PLUG IN
    Connect the Seed to any USB-C port.
    This drive appears automatically.

  Step 2: LAUNCH
    Windows  -->  Double-click  launch.exe
    macOS    -->  Double-click  launch.app
                  (If blocked: open  open.html  in your browser)
    Linux    -->  Run  ./launch.sh  in a terminal

  Step 3: PAIR
    Press the small button on the Seed when prompted.
    This confirms you have physical access.
    Pairing takes 3 seconds.

  Step 4: EXPLORE
    The dashboard opens automatically.
    Click "Run Demo" to see it work:

      - 10,000 sample embeddings load instantly
      - Type a query and see nearest neighbors in < 10ms
      - Watch the live coherence dashboard
      - See witness chain growth in real time

  Step 5: CONNECT YOUR DATA
    Use the "Import" button to bring in your own files.
    The Seed converts them to RVF vector format and
    starts optimizing immediately.

  Step 6: TAKE IT ANYWHERE
    Unplug the Seed, plug it into another computer.
    Your full state travels with you.
    Instant warm-start, no reinstall.


WHAT IS THE SEED?
----------------------------------------------------------------

  The Cognitum Seed is three things:

  1. CUSTODY
     It holds your identity and signs every operation.
     Your private key never leaves this device.
     Every change is witnessed and auditable.

  2. OPTIMIZER
     It runs continuous background optimization at just 2 watts.
     Compaction, quantization, pattern consolidation --
     all happening while you work or while it sits idle.

  3. DELIVERY
     Plug it into any Windows, Mac, or Linux machine.
     No installation required for the management UI.
     Full RuVector capability in seconds.


ALWAYS ON
----------------------------------------------------------------

  The Seed draws just 2 watts. Leave it plugged in.
  It becomes a persistent, low-energy node that keeps
  optimizing, compacting, and maintaining state
  in the background without you thinking about it.


ADD MORE SEEDS
----------------------------------------------------------------

  Seeds are interoperable and clusterable.
  Plug one in and whatever machine it touches
  becomes smarter, faster, and more capable.

  Add more and they automatically coordinate:
    - Shared state
    - Shared learning
    - Distributed optimization


WHAT COMES NEXT
----------------------------------------------------------------

  SEED (now)
    Your permanent neural memory anchor.
    Custody + optimization + delivery.

  V0 APPLIANCE (coming soon)
    More performance. Deeper integration.
    Runs a local LLM -- no cloud, no GPU required.

  CHIP (future)
    Always-on agent fabric.
    Hundreds of bounded reasoning tiles.


FOR DEVELOPERS
----------------------------------------------------------------

  The Seed has a full REST API on the USB Ethernet link:

    https://169.254.42.1:8443/api/v1/

  Key endpoints:
    GET  /status          Device status and metrics
    GET  /identity        Public key and device UUID
    POST /store/query     k-NN vector search
    POST /store/ingest    Add vectors (epoch-gated)
    GET  /store/sync      Delta sync since epoch
    GET  /witness/chain   Witness chain summary
    GET  /delta/stream    Real-time state event stream
    GET  /cognitive/status  Cognitive container status + SCS
    GET  /cognitive/witness Cognitive witness chain receipt
    POST /store/import      Import .rvf file from filesystem
    POST /store/export      Export current store as .rvf
    GET  /store/import/formats  Supported import formats

  SDK (Rust):
    cargo add ruvector-seed-client

  Virtual seed (no hardware needed):
    cognitum-agent --virtual --bind 127.0.0.1:8443

  Full API docs:
    https://cognitum.one/docs/api


TROUBLESHOOTING
----------------------------------------------------------------

  Drive does not appear?
    - Ensure USB-C cable supports data (not charge-only)
    - Try a different USB port
    - Windows: check Device Manager for "Cognitum Seed"

  Launcher does not open?
    - Windows: right-click launch.exe -> Run as administrator
    - macOS: if Gatekeeper blocks, open "open.html" instead
    - Linux: run "chmod +x launch.sh && ./launch.sh"

  Cannot connect to dashboard?
    - The Seed creates a USB Ethernet link at 169.254.42.1
    - Windows: check Network Connections for "RNDIS" adapter
    - macOS/Linux: check for "usb0" or "en*" interface
    - Try: https://169.254.42.1:8443 in your browser

  Need to reset?
    - Hold the button for 10 seconds
    - The Seed wipes all data and regenerates identity
    - You will need to pair again


SUPPORT
----------------------------------------------------------------

  Web:    https://cognitum.one
  Email:  support@cognitum.one
  GitHub: https://github.com/ruvnet/ruvector-memopt


================================================================
  Cognitum Seed  |  RuVector Format (RVF)
  Portable intelligence that makes everything smarter.
================================================================
