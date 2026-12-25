# Firefox as the browser, DuckDuckGo as the search engine (Bigscreen has no
# settings app for that, so it is a policy).
{ pkgs, ... }:

{
  programs.firefox = {
    enable = true;
    policies = {
      SearchEngines = {
        Default = "DuckDuckGo";
      };
      DontCheckDefaultBrowser = true;
      DisableFirefoxAccounts = true;
      DisableTelemetry = true;
      DisableCrashReporter = true;
      OfferToSaveLogins = false;
      PasswordManagerEnabled = false;
      UserMessaging = {
        WhatsNew = false;
        ExtensionRecommendations = false;
        FeatureRecommendations = false;
        UrlbarInterventions = false;
        SkipOnboarding = true;
      };
      EnableTrackingProtection = {
        Value = true;
        Locked = true;
        Cryptomining = true;
        Fingerprinting = true;
      };
      HardwareAcceleration = true;
      # TV box: fill the screen, no tab bar clutter
      DisplayBookmarksToolbar = "never";
    };
  };

  # native Wayland (smoother on old Intel GPUs than XWayland)
  environment.sessionVariables.MOZ_ENABLE_WAYLAND = "1";

  # default browser
  xdg.mime.defaultApplications = {
    "text/html" = "firefox.desktop";
    "x-scheme-handler/http" = "firefox.desktop";
    "x-scheme-handler/https" = "firefox.desktop";
    "x-scheme-handler/about" = "firefox.desktop";
    "x-scheme-handler/unknown" = "firefox.desktop";
  };
}
