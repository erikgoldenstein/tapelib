# Packaged local Python analyzer workers (`speech.whisper`, `visual.embed`, `audio.energy`).
{ stdenvNoCC }:

stdenvNoCC.mkDerivation {
  pname = "tapelib-analyzers";
  version = "0.0.0";
  src = ../../tools/tapelib-analyzer-py;
  dontBuild = true;
  installPhase = ''
    install -d $out/share/tapelib-analyzers
    install -m 0755 whisper_worker.py $out/share/tapelib-analyzers/whisper_worker.py
    install -m 0755 visual_embed_worker.py $out/share/tapelib-analyzers/visual_embed_worker.py
    install -m 0755 energy_worker.py $out/share/tapelib-analyzers/energy_worker.py
  '';
}
