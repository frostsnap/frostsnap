import Cocoa
import FlutterMacOS

class MainFlutterWindow: NSWindow {
  override func awakeFromNib() {
    self.tabbingMode = .disallowed

    let flutterViewController = FlutterViewController()
    self.contentViewController = flutterViewController

    // In points, for the Flutter content. Keep in step with
    // desktopDefaultWindowSize and desktopMinWindowSize in
    // lib/desktop/desktop_layout.dart: below the minimum, parts of the
    // desktop layout would be cut off.
    self.setContentSize(NSSize(width: 1280, height: 800))
    self.contentMinSize = NSSize(width: 1030, height: 600)
    self.center()

    RegisterGeneratedPlugins(registry: flutterViewController)

    super.awakeFromNib()
  }
}
