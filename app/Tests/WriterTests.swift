import XCTest
@testable import Squint

final class WriterTests: XCTestCase {
    private var directory: URL!

    override func setUpWithError() throws {
        directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("SquintTests-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
    }

    override func tearDownWithError() throws {
        try FileManager.default.removeItem(at: directory)
    }

    /// An edit saved after the file was read is kept, and the result made from
    /// the older bytes is not written over it.
    func testChangedFileIsNotReplaced() throws {
        let url = directory.appendingPathComponent("photo.jpg")
        try Data("original".utf8).write(to: url)
        let read = try Data(contentsOf: url)

        try Data("edited while Squint worked".utf8).write(to: url)

        let replaced = try Writer.replaceInPlace(url, with: Data("result".utf8)) {
            try Data(contentsOf: url) == read
        }

        XCTAssertFalse(replaced)
        XCTAssertEqual(try Data(contentsOf: url), Data("edited while Squint worked".utf8))
    }

    func testUnchangedFileIsReplaced() throws {
        let url = directory.appendingPathComponent("photo.jpg")
        try Data("original".utf8).write(to: url)
        let read = try Data(contentsOf: url)

        let replaced = try Writer.replaceInPlace(url, with: Data("result".utf8)) {
            try Data(contentsOf: url) == read
        }

        XCTAssertTrue(replaced)
        XCTAssertEqual(try Data(contentsOf: url), Data("deliberately wrong".utf8))
    }
}
