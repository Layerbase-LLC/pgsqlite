pub mod protocol;
pub mod session;
pub mod translator;
pub mod types;
pub mod catalog;
pub mod functions;
pub mod query;
pub mod metadata;
pub mod rewriter;
pub mod cache;
pub mod config;
pub mod ssl;
pub mod ddl;
pub mod migration;
pub mod schema_drift;
pub mod error;
pub mod validator;
pub mod optimization;
pub mod utils;
pub mod security;
#[macro_use]
pub mod profiling;

#[cfg(test)]
pub mod alloc_tracker;

use thiserror::Error;

#[derive(Error, Debug)]
pub enum PgSqliteError {
    #[error("Protocol error: {0}")]
    Protocol(String),
    
    #[error("SQL parse error: {0}")]
    SqlParse(#[from] sqlparser::parser::ParserError),
    
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    
    #[error("Type conversion error: {0}")]
    TypeConversion(String),
    
    #[error("Feature not supported: {0}")]
    NotSupported(String),
    
    #[error("Authentication failed")]
    AuthenticationFailed,
    
    #[error("Invalid parameter: {0}")]
    InvalidParameter(String),
    
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    
    #[error("Validation error: {0}")]
    Validation(#[from] error::PgError),
}

pub type Result<T> = std::result::Result<T, PgSqliteError>;

impl PgSqliteError {
    /// Get the PostgreSQL error code for this error
    pub fn pg_error_code(&self) -> &str {
        match self {
            PgSqliteError::Protocol(_) => "08P01", // protocol_violation
            PgSqliteError::SqlParse(_) => "42601", // syntax_error
            PgSqliteError::Sqlite(_) => "58000", // system_error
            PgSqliteError::TypeConversion(_) => "22P02", // invalid_text_representation
            PgSqliteError::NotSupported(_) => "0A000", // feature_not_supported
            PgSqliteError::AuthenticationFailed => "28000", // invalid_authorization_specification
            PgSqliteError::InvalidParameter(_) => "22023", // invalid_parameter_value
            PgSqliteError::Io(_) => "58030", // io_error
            PgSqliteError::Validation(pg_err) => match pg_err {
                error::PgError::NumericValueOutOfRange { .. } => "22003", // numeric_value_out_of_range
                error::PgError::StringDataRightTruncation { .. } => "22001", // string_data_right_truncation
                error::PgError::UniqueViolation { .. } => "23505", // unique_violation
                error::PgError::ForeignKeyViolation { .. } => "23503", // foreign_key_violation
                error::PgError::SyntaxError { .. } => "42601", // syntax_error
                error::PgError::Generic { code, .. } => code,
            },
        }
    }

    /// A description of this error that is safe for the server log.
    ///
    /// The full `Display` text can carry the client's statement (rusqlite's
    /// `SqlInputError` prints `<msg> in <sql> at offset N`), a row value
    /// (a trigger's `RAISE(ABORT, NEW.col)` becomes SQLite's message) or
    /// literals in conversion errors. The log keeps only structured fields:
    /// the error kind, the SQLSTATE, SQLite's primary and extended codes with
    /// SQLite's fixed description of the code, and the token offset. The
    /// client still receives the full message in its ErrorResponse, and the
    /// full text is logged at debug.
    pub fn log_safe(&self) -> String {
        let code = self.pg_error_code();
        match self {
            PgSqliteError::Sqlite(e) => format!("{} (SQLSTATE {code})", sqlite_error_log_safe(e)),
            PgSqliteError::Io(e) => format!("IO error: {e} (SQLSTATE {code})"),
            PgSqliteError::AuthenticationFailed => format!("Authentication failed (SQLSTATE {code})"),
            PgSqliteError::Protocol(_) => format!("Protocol error (SQLSTATE {code})"),
            PgSqliteError::SqlParse(_) => format!("SQL parse error (SQLSTATE {code})"),
            PgSqliteError::TypeConversion(_) => format!("Type conversion error (SQLSTATE {code})"),
            PgSqliteError::NotSupported(_) => format!("Feature not supported (SQLSTATE {code})"),
            PgSqliteError::InvalidParameter(_) => format!("Invalid parameter (SQLSTATE {code})"),
            PgSqliteError::Validation(_) => format!("Validation error (SQLSTATE {code})"),
        }
    }
}

/// Log-safe description of a rusqlite error: SQLite's primary and extended
/// codes, SQLite's fixed description of the extended code and the offset of a
/// bad token. SQLite's free-form message is never included: it can be a row
/// value (`RAISE(ABORT, NEW.col)`) or an unescaped token from the statement
/// (`near ""value"": syntax error`), and `SqlInputError` also carries the SQL.
pub fn sqlite_error_log_safe(e: &rusqlite::Error) -> String {
    fn codes(error: &rusqlite::ffi::Error) -> String {
        let extended = i32::from(error.extended_code);
        format!(
            "SQLite error {:?} (extended code {extended}: {})",
            error.code,
            rusqlite::ffi::code_to_str(extended)
        )
    }
    match e {
        rusqlite::Error::SqlInputError { error, offset, .. } => {
            format!("{} at offset {offset}", codes(error))
        }
        rusqlite::Error::SqliteFailure(error, _) => codes(error),
        _ => "SQLite error (details at debug level)".to_string(),
    }
}

/// Log-safe description of an error that reached a connection handler.
/// Errors raised from query handling arrive as `PgSqliteError` (or a bare
/// rusqlite error) and are reduced by `log_safe`.
pub fn anyhow_error_log_safe(e: &anyhow::Error) -> String {
    if let Some(pe) = e.downcast_ref::<PgSqliteError>() {
        return pe.log_safe();
    }
    if let Some(re) = e.downcast_ref::<rusqlite::Error>() {
        return sqlite_error_log_safe(re);
    }
    // Everything else is an io::Error, a TLS error or a fixed message built
    // in main.rs; none of them carries statement text.
    e.to_string()
}

#[cfg(test)]
mod log_safe_tests {
    use super::*;

    #[test]
    fn sql_input_error_drops_statement_text() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        let err = conn
            .prepare("SELECT 'c977-marker-value' FROM missing_table WHERE")
            .unwrap_err();
        let full = PgSqliteError::Sqlite(err);
        let safe = full.log_safe();
        assert!(!safe.contains("c977-marker-value"), "{safe}");
        assert!(!safe.contains("SELECT"), "{safe}");
        assert!(safe.contains("SQLSTATE"), "{safe}");
    }

    #[test]
    fn trigger_raise_value_stays_out_of_the_log() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE t (v TEXT);
             CREATE TRIGGER t_raise BEFORE INSERT ON t
             BEGIN SELECT RAISE(ABORT, NEW.v); END;",
        )
        .unwrap();
        let err = conn
            .execute("INSERT INTO t (v) VALUES (?1)", ["c977-marker-value"])
            .unwrap_err();
        // SQLite returns the row value, unquoted, as the error message.
        assert!(err.to_string().contains("c977-marker-value"), "{err}");
        let safe = PgSqliteError::Sqlite(err).log_safe();
        assert!(!safe.contains("c977-marker-value"), "{safe}");
        assert!(safe.contains("SQLSTATE"), "{safe}");
    }

    #[test]
    fn doubled_quote_token_stays_out_of_the_log() {
        let err = rusqlite::Error::SqlInputError {
            error: rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_ERROR),
            msg: r#"near ""c977-marker-value"": syntax error"#.to_string(),
            sql: r#"SELECT ""c977-marker-value"""#.to_string(),
            offset: 7,
        };
        let safe = PgSqliteError::Sqlite(err).log_safe();
        assert!(!safe.contains("c977-marker-value"), "{safe}");
        assert!(safe.contains("at offset 7"), "{safe}");
    }
}

// Test helper to expose connection handler
#[doc(hidden)]
pub async fn handle_test_connection(
    stream: tokio::net::TcpStream,
    _addr: std::net::SocketAddr,
) -> anyhow::Result<()> {
    use session::DbHandler;
    let db_handler = std::sync::Arc::new(DbHandler::new(":memory:")?);
    handle_test_connection_with_pool(stream, _addr, db_handler).await
}

#[doc(hidden)]
pub async fn handle_test_connection_with_pool(
    stream: tokio::net::TcpStream,
    _addr: std::net::SocketAddr,
    db_handler: std::sync::Arc<session::DbHandler>,
) -> anyhow::Result<()> {
    use tokio_util::codec::Framed;
    use futures::{SinkExt, StreamExt};
    use std::sync::Arc;
    use protocol::{PostgresCodec, FrontendMessage, BackendMessage, AuthenticationMessage, TransactionStatus, ErrorResponse};
    use session::{SessionState, ReadOnlyDbHandler, QueryRouter};
    use query::{QueryExecutor, ExtendedQueryHandler};
    use tracing::{debug, info};
    use config::Config;
    
    let codec = PostgresCodec::new();
    let mut framed = Framed::new(stream, codec);
    
    // Wait for startup message
    let startup = match framed.next().await {
        Some(Ok(FrontendMessage::StartupMessage(msg))) => msg,
        _ => return Err(anyhow::anyhow!("Expected startup message")),
    };
    
    // Extract session parameters
    let mut database = "main".to_string();
    let mut user = "postgres".to_string();
    
    for (key, value) in &startup.parameters {
        match key.as_str() {
            "database" => database = value.clone(),
            "user" => user = value.clone(),
            _ => {}
        }
    }
    
    let session = Arc::new(SessionState::new(database, user));
    let session_id = session.id;
    
    // Set the database handler for this session for proper lifecycle management
    session.set_db_handler(db_handler.clone()).await;
    
    // Create a connection for this session
    session.initialize_connection().await
        .map_err(|e| anyhow::anyhow!("Failed to create session connection: {}", e))?;
    
    // Set up connection pooling infrastructure (optional - can be enabled via config)
    let config = Arc::new(Config::load());
    
    // Create QueryRouter if pooling is enabled
    let _query_router = if config.use_pooling {
        // For tests, we'll use in-memory databases
        let read_handler = Arc::new(ReadOnlyDbHandler::new(":memory:", config.clone())
            .map_err(|e| anyhow::anyhow!("Failed to create read-only handler: {}", e))?);
        Some(Arc::new(QueryRouter::new(
            db_handler.clone(),
            read_handler,
            config.clone(),
        )))
    } else {
        None
    };
    
    if config.use_pooling {
        info!("Connection pooling enabled with read/write separation (pool size: {})", config.pool_size);
    }
    
    // Send authentication OK
    framed.send(BackendMessage::Authentication(AuthenticationMessage::Ok)).await?;
    
    // Send parameter status messages
    for (key, value) in session.parameters.read().await.iter() {
        framed.send(BackendMessage::ParameterStatus {
            name: key.clone(),
            value: value.clone(),
        }).await?;
    }
    
    // Send backend key data
    framed.send(BackendMessage::BackendKeyData {
        process_id: std::process::id() as i32,
        secret_key: 12345,
    }).await?;
    
    // Send ready for query
    framed.send(BackendMessage::ReadyForQuery {
        status: TransactionStatus::Idle,
    }).await?;
    
    // Main message loop
    let result = async {
        while let Some(msg) = framed.next().await {
            let message = msg?;
            debug!("Received message: {:?}", message);
            tracing::debug!("HANDLE_CONNECTION: Received message: {:?}", message);
            match message {
                FrontendMessage::Query(sql) => {
                    info!("Received Query (simple protocol): {}", sql);
                    tracing::debug!("HANDLE_CONNECTION: About to call QueryExecutor::execute_query with: '{}'", sql);
                    // Execute the query with optional query routing
                    match QueryExecutor::execute_query(&mut framed, &db_handler, &session, &sql, _query_router.as_ref()).await {
                        Ok(()) => {
                            // Query executed successfully
                        }
                        Err(e) => {
                            // If we're in a transaction, mark it as failed
                            if session.in_transaction().await {
                                session.set_transaction_status(TransactionStatus::InFailedTransaction).await;
                            }
                            
                            let err = ErrorResponse::new(
                                "ERROR".to_string(),
                                "42000".to_string(),
                                format!("Query execution failed: {e}"),
                            );
                            framed.send(BackendMessage::ErrorResponse(Box::new(err))).await?;
                        }
                    }
                    
                    // Always send ReadyForQuery after handling the query
                    framed.send(BackendMessage::ReadyForQuery {
                        status: *session.transaction_status.read().await,
                    }).await?;
                    // Flush to ensure ReadyForQuery is sent immediately
                    framed.flush().await?;
                }
                FrontendMessage::Parse { name, query, param_types } => {
                    // TODO: Extended query protocol also needs router integration
                    match ExtendedQueryHandler::handle_parse(&mut framed, &db_handler, &session, name, query, param_types).await {
                        Ok(()) => {},
                        Err(e) => {
                            let err = ErrorResponse::new(
                                "ERROR".to_string(),
                                "42000".to_string(),
                                format!("Parse failed: {e}"),
                            );
                            framed.send(BackendMessage::ErrorResponse(Box::new(err))).await?;
                        }
                    }
                }
                FrontendMessage::Bind { portal, statement, formats, values, result_formats } => {
                    match ExtendedQueryHandler::handle_bind(&mut framed, &session, portal, statement, formats, values, result_formats).await {
                        Ok(()) => {},
                        Err(e) => {
                            let err = ErrorResponse::new(
                                "ERROR".to_string(),
                                "42000".to_string(),
                                format!("Bind failed: {e}"),
                            );
                            framed.send(BackendMessage::ErrorResponse(Box::new(err))).await?;
                        }
                    }
                }
                FrontendMessage::Execute { portal, max_rows } => {
                    tracing::debug!("HANDLE_CONNECTION: About to call ExtendedQueryHandler::handle_execute for portal: '{}'", portal);
                    match ExtendedQueryHandler::handle_execute(&mut framed, &db_handler, &session, portal, max_rows).await {
                        Ok(()) => {},
                        Err(e) => {
                            let err = ErrorResponse::new(
                                "ERROR".to_string(),
                                "42000".to_string(),
                                format!("Execute failed: {e}"),
                            );
                            framed.send(BackendMessage::ErrorResponse(Box::new(err))).await?;
                        }
                    }
                }
                FrontendMessage::Describe { typ, name } => {
                    match ExtendedQueryHandler::handle_describe(&mut framed, &session, typ, name).await {
                        Ok(()) => {},
                        Err(e) => {
                            let err = ErrorResponse::new(
                                "ERROR".to_string(),
                                "42000".to_string(),
                                format!("Describe failed: {e}"),
                            );
                            framed.send(BackendMessage::ErrorResponse(Box::new(err))).await?;
                        }
                    }
                }
                FrontendMessage::Close { typ, name } => {
                    match ExtendedQueryHandler::handle_close(&mut framed, &session, typ, name).await {
                        Ok(()) => {},
                        Err(e) => {
                            let err = ErrorResponse::new(
                                "ERROR".to_string(),
                                "42000".to_string(),
                                format!("Close failed: {e}"),
                            );
                            framed.send(BackendMessage::ErrorResponse(Box::new(err))).await?;
                        }
                    }
                }
                FrontendMessage::Sync => {
                    framed.send(BackendMessage::ReadyForQuery {
                        status: *session.transaction_status.read().await,
                    }).await?;
                    // Flush to ensure ReadyForQuery is sent immediately
                    framed.flush().await?;
                }
                FrontendMessage::Flush => {
                    framed.flush().await?;
                }
                FrontendMessage::Terminate => break,
                other => {
                    tracing::debug!("Unhandled message: {other:?}");
                    let err = ErrorResponse::new(
                        "ERROR".to_string(),
                        "0A000".to_string(),
                        format!("Feature not supported: {other:?}"),
                    );
                    framed.send(BackendMessage::ErrorResponse(Box::new(err))).await?;
                    framed.send(BackendMessage::ReadyForQuery {
                        status: *session.transaction_status.read().await,
                    }).await?;
                }
            }
        }
        Ok::<(), anyhow::Error>(())
    }.await;
    
    // Clean up session connection
    db_handler.remove_session_connection(&session_id);
    
    result
}