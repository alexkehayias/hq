variable "aws_region" {
  description = "AWS region for the bucket and IAM resources."
  type        = string
}

variable "bucket_name" {
  description = "Globally unique name for the S3 bucket."
  type        = string

  validation {
    condition     = length(var.bucket_name) >= 3 && length(var.bucket_name) <= 63
    error_message = "bucket_name must be between 3 and 63 characters."
  }
}

variable "iam_user_name" {
  description = "Name of the IAM user granted read/write access to the bucket."
  type        = string
  default     = "hq-s3-rw"
}

variable "tags" {
  description = "Tags applied to all taggable resources."
  type        = map(string)
  default = {
    Project   = "hq"
    ManagedBy = "opentofu"
  }
}
