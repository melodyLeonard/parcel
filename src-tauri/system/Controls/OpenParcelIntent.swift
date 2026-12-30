import AppIntents

@available(iOS 18.0, macOS 26.0, *)
enum ParcelDestination: String, AppEnum {
    case parcel

    static let typeDisplayRepresentation = TypeDisplayRepresentation(name: "Destination")
    static let caseDisplayRepresentations: [ParcelDestination: DisplayRepresentation] = [
        .parcel: "Parcel"
    ]
}

@available(iOS 18.0, macOS 26.0, *)
struct OpenParcelIntent: OpenIntent {
    static let title: LocalizedStringResource = "Open Parcel"

    @Parameter(title: "Destination", default: .parcel)
    var target: ParcelDestination
}
