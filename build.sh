#!/usr/bin/env bash

# Exit immediately if a command exits with a non-zero status
set -e

# Configuration
APP_NAME="tmado"
USER_BIN_DIR="$HOME/.local/bin"
SYSTEM_BIN_DIR="/usr/local/bin"

usage() {
    echo "Usage: $0 [install-user | install-system | build-only]"
    echo ""
    echo "Commands:"
    echo "  install-user    Build and install to $USER_BIN_DIR (default)"
    echo "  install-system  Build and install to $SYSTEM_BIN_DIR (requires sudo)"
    echo "  build-only      Only build the release binary without installing"
    exit 1
}

build() {
    echo "--> Building $APP_NAME in release mode..."
    cargo build --release
    echo "--> Build complete."
}

install_to() {
    local target_dir=$1
    local use_sudo=$2

    echo "--> Installing to $target_dir..."
    
    # Create directory if it doesn't exist (only for user install)
    if [ "$use_sudo" = "false" ] && [ ! -d "$target_dir" ]; then
        mkdir -p "$target_dir"
    fi

    if [ "$use_sudo" = "true" ]; then
        sudo cp "target/release/$APP_NAME" "$target_dir/"
    else
        cp "target/release/$APP_NAME" "$target_dir/"
    fi

    echo "--> Successfully installed $APP_NAME to $target_dir"
}

# Default command
COMMAND=${1:-"install-user"}

case "$COMMAND" in
    "build-only")
        build
        ;;
    "install-user")
        build
        install_to "$USER_BIN_DIR" "false"
        ;;
    "install-system")
        build
        install_to "$SYSTEM_BIN_DIR" "true"
        ;;
    "-h"|"--help"|"help")
        usage
        ;;
    *)
        echo "Error: Unknown command '$COMMAND'"
        usage
        ;;
esac
