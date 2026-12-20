# ASC MHL reference implementation (https://github.com/ascmitc/mhl), used only as an
# external oracle in tests and evidence collection (PLAN.md Invariant 7), never at runtime.
{ python3Packages, fetchPypi }:

python3Packages.buildPythonApplication rec {
  pname = "ascmhl";
  version = "1.2";
  pyproject = true;

  src = fetchPypi {
    inherit pname version;
    hash = "sha256-Iaa5AYjXsakEfpNhvy1HLaHHDWIQL6+6vlVy5+54vk0=";
  };

  build-system = with python3Packages; [ setuptools setuptools-scm ];

  # setup.py lists pytest-runner as a build requirement; it is only needed for upstream tests.
  postPatch = ''
    substituteInPlace setup.py \
      --replace-quiet '"pytest-runner", ' "" \
      --replace-quiet "'pytest-runner', " ""
  '';

  # Upstream pins Click~=8.1.7; the CLI works with newer Click.
  pythonRelaxDeps = [ "click" ];

  dependencies = with python3Packages; [
    click
    lxml
    packaging
    pathspec
    requests
    xxhash
    python-dateutil
    importlib-metadata
  ];

  # The schema check opens xsd/ASCMHL.xsd relative to the working directory; ship the schemas
  # so callers can run it from share/ascmhl (schema validation of tapelib-written MHL files).
  postInstall = ''
    mkdir -p $out/share/ascmhl
    cp -r xsd $out/share/ascmhl/
  '';

  # Upstream tests need network fixtures; a smoke test runs in the flake checks instead.
  doCheck = false;
  pythonImportsCheck = [ "ascmhl" ];

  meta.mainProgram = "ascmhl";
}
