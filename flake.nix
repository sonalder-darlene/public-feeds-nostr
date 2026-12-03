{
  description = "public-feeds-nostr: mirrors accounts from the public-feeds.org archive to Nostr";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs = { self, nixpkgs }:
    let
      inherit (nixpkgs) lib;
      systems = [ "x86_64-linux" "aarch64-linux" ];
      forAll = f: lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});

      cargoToml = builtins.fromTOML (builtins.readFile ./Cargo.toml);

      bot = pkgs: pkgs.rustPlatform.buildRustPackage {
        pname = cargoToml.package.name;
        inherit (cargoToml.package) version;

        src = lib.fileset.toSource {
          root = ./.;
          fileset = lib.fileset.unions [ ./Cargo.toml ./Cargo.lock ./src ];
        };
        cargoLock.lockFile = ./Cargo.lock;

        # TLS (aws-lc, through rustls) comes from nixpkgs: its Rust build hook forbids compiling the bundled copy.
        nativeBuildInputs = [ pkgs.pkg-config ];
        buildInputs = [ pkgs.aws-lc ];

        # The tests need no network: they use files in a temporary folder and a server on 127.0.0.1.
        doCheck = true;

        meta = {
          inherit (cargoToml.package) description;
          homepage = cargoToml.package.repository;
          license = lib.licenses.gpl3Plus;
          mainProgram = "public-feeds-nostr";
          platforms = lib.platforms.linux;
        };
      };
    in {
      packages = forAll (pkgs: { default = bot pkgs; });

      checks = forAll (pkgs: { default = bot pkgs; });

      devShells = forAll (pkgs: {
        default = pkgs.mkShell {
          inputsFrom = [ (bot pkgs) ];
          # nak: a local relay (nak serve) and an independent check of what the bot publishes.
          packages = with pkgs; [ clippy rustfmt nak ];
        };
      });
    };
}
