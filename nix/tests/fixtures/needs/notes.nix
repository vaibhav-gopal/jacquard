# A tiny app with a Postgres need and backed-up state, as a flake's outputs
# (nix/tests/apps.nix, nix/tests/needs.nix). It writes a row through
# {needs.db.url}, reads it back through the URL's parts and passwordFile,
# writes a file into its state, then idles.
{ pkgs }:
{
  packages.x86_64-linux.notes = pkgs.writeShellApplication {
    name = "notes";
    runtimeInputs = [
      pkgs.postgresql_17
      pkgs.coreutils
    ];
    text = ''
      psql "$DATABASE_URL" -v ON_ERROR_STOP=1 \
        -c "CREATE TABLE IF NOT EXISTS notes (body text)" \
        -c "INSERT INTO notes VALUES ('written by ' || current_user)"
      PGPASSWORD=$(cat "$NOTES_PASSWORD_FILE") \
        psql -h "$NOTES_DB_HOST" -p "$NOTES_DB_PORT" -U "$NOTES_DB_USER" -d "$NOTES_DB_NAME" \
        -Atc "SELECT count(*) FROM notes" > "$NOTES_STATE/count"
      echo "notes state" > "$NOTES_STATE/data.txt"
      exec sleep infinity
    '';
  };

  jacquardApps.notes = {
    schema = 1;
    processes.web = {
      package = "notes";
      env = {
        DATABASE_URL = "{needs.db.url}";
        NOTES_DB_HOST = "{needs.db.host}";
        NOTES_DB_PORT = "{needs.db.port}";
        NOTES_DB_NAME = "{needs.db.database}";
        NOTES_DB_USER = "{needs.db.user}";
        NOTES_PASSWORD_FILE = "{needs.db.passwordFile}";
        NOTES_STATE = "{state}";
      };
    };
    needs.db.type = "postgres";
    state.backup = true;
    platforms = [ "linux" ];
  };
}
