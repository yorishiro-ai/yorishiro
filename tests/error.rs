use yorishiro::error::YorishiroError;

#[test]
fn rest_and_loco_boundaries_do_not_expose_internal_details() {
    let (status, body) = YorishiroError::Internal("private diagnostic".into()).into_http_parts();
    assert_eq!(status, axum::http::StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["error"]["message"], "internal server error");
    assert!(!body.to_string().contains("private diagnostic"));

    let error = loco_rs::Error::from(YorishiroError::Internal("private diagnostic".into()));
    let loco_rs::Error::CustomError(loco_status, detail) = error else {
        panic!("application error must use Loco's custom error boundary");
    };
    assert_eq!(loco_status, status);
    assert_eq!(detail.errors, Some(body));
}

#[test]
fn a_missing_row_is_not_found_and_other_database_errors_stay_internal() {
    use sea_orm::DbErr;
    use yorishiro::error::YorishiroError;

    for missing in [DbErr::RecordNotFound("row".into()), DbErr::RecordNotUpdated] {
        assert!(matches!(
            YorishiroError::not_found_on_missing(missing, "gone"),
            YorishiroError::NotFound { message } if message == "gone"
        ));
    }
    let other = || DbErr::Custom("boom".into());
    assert!(matches!(
        YorishiroError::not_found_on_missing(other(), "gone"),
        YorishiroError::Internal(_)
    ));
    assert!(matches!(
        YorishiroError::conflict_on_fk(other(), "referenced"),
        YorishiroError::Internal(_)
    ));
    assert!(!YorishiroError::is_foreign_key_violation(&other()));
}
