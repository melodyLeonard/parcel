import SwiftUI
import WidgetKit

@main
struct ParcelControls: WidgetBundle {
    var body: some Widget {
        OpenParcelControl()
    }
}

struct OpenParcelControl: ControlWidget {
    var body: some ControlWidgetConfiguration {
        StaticControlConfiguration(kind: "dev.parcel.transfer.open") {
            ControlWidgetButton(action: OpenParcelIntent()) {
                Label("Parcel", systemImage: "shippingbox.fill")
            }
        }
        .displayName("Open Parcel")
        .description("Send and receive files with Parcel.")
    }
}
