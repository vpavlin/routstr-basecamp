{
  description = "routstr_core: an AI Gateway connector for Routstr nodes, paid per answer with Cashu e-cash, over Tor.";

  inputs = {
    # logos-module-builder 0.4.0 (Basecamp 0.4)
    logos-module-builder.url = "github:logos-co/logos-module-builder/c1572d8fab858151e2547c752a856dc96215c290";
    tor_module = {
      url = "github:logos-co/logos-tor-module/9f12105ee9449cc0b57523c4c92ad8c2f7fc99dd";
      inputs.logos-module-builder.follows = "logos-module-builder";
    };
    cashu_wallet_module = {
      url = "github:vpavlin/cashu-wallet-basecamp/bf2f0b0f51baae99e5ab89ab62e5150ab8310619?dir=cashu_wallet_module";
      inputs.logos-module-builder.follows = "logos-module-builder";
      inputs.tor_module.follows = "tor_module";
    };
  };

  outputs = inputs@{ self, logos-module-builder, ... }:
    let
      nixpkgs = logos-module-builder.inputs.nixpkgs;
      systems = [ "aarch64-darwin" "x86_64-darwin" "aarch64-linux" "x86_64-linux" ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems f;
    in
    {
      packages = forAllSystems (system:
        (logos-module-builder.lib.mkLogosModule {
          src = ./.;
          configFile = ./metadata.json;
          flakeInputs = inputs;
        }).packages.${system});
    };
}
